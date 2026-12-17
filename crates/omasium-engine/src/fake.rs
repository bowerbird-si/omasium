//! Deterministic [`FakeEngine`] implementing [`Engine`] for headless testing.
//!
//! Supports:
//! - Scripted or immediate navigations that always allocate a fresh [`DocumentId`],
//!   even when navigating to the exact same URL or reloading.
//! - Renderer crash/exit and whole-host crash injection.
//! - `Page.setWebLifecycleState` (`Frozen` / `Active`) with activity-revision checks
//!   and optional deferred completion for testing race conditions.
//! - Cooperative `CloseBrowser(false)` with scriptable `beforeunload` prompts and
//!   optional deferred `OnBeforeClose` completion.
//! - Full recording of every issued command for deterministic assertions.

use crate::contract::Engine;
use crate::types::{
    BeforeUnloadDecision, CloseMode, ContextId, ContextSpec, CreateViewSpec, DocumentId,
    EngineCapabilities, EngineError, EngineEvent, InputEvent, NavigationCommit, NavigationKind,
    RendererExitReason, TabLifecycleOp, ViewId, ViewportGeometry, WebLifecycleState,
};
use std::collections::{BTreeMap, VecDeque};

/// Recorded invocation made against [`FakeEngine`].
#[derive(Clone, Debug, PartialEq)]
pub enum RecordedCommand {
    CreateContext {
        spec: ContextSpec,
        context_id: ContextId,
    },
    DestroyContext {
        context_id: ContextId,
    },
    CreateView {
        spec: CreateViewSpec,
        view_id: ViewId,
    },
    Navigate {
        view_id: ViewId,
        url: String,
    },
    Reload {
        view_id: ViewId,
    },
    GoBack {
        view_id: ViewId,
    },
    GoForward {
        view_id: ViewId,
    },
    StopLoad {
        view_id: ViewId,
    },
    LifecycleOp {
        view_id: ViewId,
        op: TabLifecycleOp,
    },
    BumpActivityRevision {
        view_id: ViewId,
        new_revision: u64,
    },
    RespondBeforeUnload {
        view_id: ViewId,
        decision: BeforeUnloadDecision,
    },
    SendInput {
        view_id: ViewId,
        document_id: DocumentId,
        input: InputEvent,
    },
}

/// Scripted outcome for the next navigation triggered on a fake view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptedNavigation {
    /// Commit the navigation with custom metadata (optionally redirecting URL).
    Commit {
        final_url: Option<String>,
        title: String,
        has_post_data: bool,
        http_status: Option<u16>,
    },
    /// Fail the navigation with an error code and diagnostic message.
    Fail { error_code: i32, reason: String },
    /// Hold the navigation in-flight until [`FakeEngine::commit_pending_navigation`]
    /// or [`FakeEngine::fail_pending_navigation`] is called explicitly.
    Defer {
        title: String,
        has_post_data: bool,
        http_status: Option<u16>,
    },
}

/// Whether unscripted navigations commit immediately or remain pending until
/// manually committed by a test.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NavigationCommitMode {
    #[default]
    Immediate,
    Manual,
}

#[derive(Clone, Debug)]
struct PendingNavigation {
    url: String,
    title: String,
    kind: NavigationKind,
    has_post_data: bool,
    http_status: Option<u16>,
}

#[derive(Clone, Debug)]
struct HistoryEntry {
    url: String,
    title: String,
    has_post_data: bool,
    http_status: Option<u16>,
}

/// Inspectable read-only snapshot of a view inside [`FakeEngine`].
#[derive(Clone, Debug, PartialEq)]
pub struct FakeViewSnapshot {
    pub view_id: ViewId,
    pub context_id: ContextId,
    pub hidden: bool,
    pub focused: bool,
    pub lifecycle_state: WebLifecycleState,
    pub current_document_id: Option<DocumentId>,
    pub current_url: Option<String>,
    pub current_title: String,
    pub activity_revision: u64,
    pub frame_rate: u32,
    pub geometry: ViewportGeometry,
    pub is_loading: bool,
    pub closing: bool,
    pub closed: bool,
    pub crashed: bool,
    pub awaiting_before_unload: bool,
}

#[derive(Clone, Debug)]
struct FakeView {
    view_id: ViewId,
    context_id: ContextId,
    hidden: bool,
    focused: bool,
    lifecycle_state: WebLifecycleState,
    current_document_id: Option<DocumentId>,
    history: Vec<HistoryEntry>,
    history_index: Option<usize>,
    activity_revision: u64,
    frame_rate: u32,
    geometry: ViewportGeometry,
    pending_navigation: Option<PendingNavigation>,
    scripted_navigations: VecDeque<ScriptedNavigation>,
    before_unload_armed: bool,
    awaiting_before_unload: bool,
    defer_close: bool,
    defer_freeze: bool,
    pending_freeze_revision: Option<u64>,
    closing: bool,
    closed: bool,
    crashed: bool,
}

impl FakeView {
    fn current_entry(&self) -> Option<&HistoryEntry> {
        self.history_index.and_then(|idx| self.history.get(idx))
    }

    fn can_go_back(&self) -> bool {
        self.history_index.is_some_and(|idx| idx > 0)
    }

    fn can_go_forward(&self) -> bool {
        self.history_index
            .is_some_and(|idx| idx + 1 < self.history.len())
    }

    fn snapshot(&self) -> FakeViewSnapshot {
        let entry = self.current_entry();
        FakeViewSnapshot {
            view_id: self.view_id,
            context_id: self.context_id,
            hidden: self.hidden,
            focused: self.focused,
            lifecycle_state: self.lifecycle_state,
            current_document_id: self.current_document_id,
            current_url: entry.map(|e| e.url.clone()),
            current_title: entry.map(|e| e.title.clone()).unwrap_or_default(),
            activity_revision: self.activity_revision,
            frame_rate: self.frame_rate,
            geometry: self.geometry,
            is_loading: self.pending_navigation.is_some(),
            closing: self.closing,
            closed: self.closed,
            crashed: self.crashed,
            awaiting_before_unload: self.awaiting_before_unload,
        }
    }
}

/// Deterministic in-memory [`Engine`] for headless state-machine testing.
#[derive(Clone, Debug)]
pub struct FakeEngine {
    capabilities: EngineCapabilities,
    commit_mode: NavigationCommitMode,
    auto_cancel_background_before_unload: bool,
    host_incarnation: u64,
    next_context_id: u64,
    next_view_id: u64,
    next_document_id: u64,
    contexts: BTreeMap<ContextId, ContextSpec>,
    views: BTreeMap<ViewId, FakeView>,
    events: VecDeque<EngineEvent>,
    commands: Vec<RecordedCommand>,
}

impl Default for FakeEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeEngine {
    /// Create a new [`FakeEngine`] in immediate-commit mode with full capabilities.
    #[must_use]
    pub fn new() -> Self {
        Self {
            capabilities: EngineCapabilities::default(),
            commit_mode: NavigationCommitMode::Immediate,
            auto_cancel_background_before_unload: false,
            host_incarnation: 1,
            next_context_id: 1,
            next_view_id: 1,
            next_document_id: 1,
            contexts: BTreeMap::new(),
            views: BTreeMap::new(),
            events: VecDeque::new(),
            commands: Vec::new(),
        }
    }

    /// Override the advertised [`EngineCapabilities`].
    #[must_use]
    pub fn with_capabilities(mut self, capabilities: EngineCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Configure whether unscripted navigations commit immediately or stay pending.
    #[must_use]
    pub fn with_commit_mode(mut self, mode: NavigationCommitMode) -> Self {
        self.commit_mode = mode;
        self
    }

    /// When enabled, cooperative close on a hidden view with an armed
    /// `beforeunload` handler automatically cancels via `Continue(false, "")`
    /// and emits `BeforeUnloadCancelled` (`docs/memory.md` §2.4).
    pub fn set_auto_cancel_background_before_unload(&mut self, enabled: bool) {
        self.auto_cancel_background_before_unload = enabled;
    }

    /// Inspect every command dispatched to this fake engine in order.
    #[must_use]
    pub fn recorded_commands(&self) -> &[RecordedCommand] {
        &self.commands
    }

    /// Clear the recorded command log.
    pub fn clear_recorded_commands(&mut self) {
        self.commands.clear();
    }

    /// Return the number of active contexts.
    #[must_use]
    pub fn context_count(&self) -> usize {
        self.contexts.len()
    }

    /// Return the context specification for `context_id`, if present.
    #[must_use]
    pub fn context_spec(&self, context_id: ContextId) -> Option<&ContextSpec> {
        self.contexts.get(&context_id)
    }

    /// Return the number of currently live (non-closed) views.
    #[must_use]
    pub fn live_view_count(&self) -> usize {
        self.views.values().filter(|v| !v.closed).count()
    }

    /// Snapshot the current state of `view_id`.
    #[must_use]
    pub fn view_snapshot(&self, view_id: ViewId) -> Option<FakeViewSnapshot> {
        self.views.get(&view_id).map(FakeView::snapshot)
    }

    /// Return the current host incarnation counter (incremented on host crash).
    #[must_use]
    pub fn host_incarnation(&self) -> u64 {
        self.host_incarnation
    }

    /// Queue a scripted outcome for the next navigation on `view_id`.
    pub fn script_next_navigation(
        &mut self,
        view_id: ViewId,
        outcome: ScriptedNavigation,
    ) -> Result<(), EngineError> {
        let view = self.live_view_mut(view_id)?;
        view.scripted_navigations.push_back(outcome);
        Ok(())
    }

    /// Arm or disarm a `beforeunload` dialog handler on `view_id`.
    pub fn set_before_unload_handler(
        &mut self,
        view_id: ViewId,
        armed: bool,
    ) -> Result<(), EngineError> {
        let view = self.live_view_mut(view_id)?;
        view.before_unload_armed = armed;
        Ok(())
    }

    /// Control whether closing `view_id` stays in `ViewClosing` until
    /// [`FakeEngine::complete_deferred_close`] is called.
    pub fn set_defer_close(&mut self, view_id: ViewId, deferred: bool) -> Result<(), EngineError> {
        let view = self.live_view_mut(view_id)?;
        view.defer_close = deferred;
        Ok(())
    }

    /// Complete a deferred close, emitting `ViewClosed` (`OnBeforeClose`).
    pub fn complete_deferred_close(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let view = self
            .views
            .get_mut(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        if !view.closing || view.closed {
            return Err(EngineError::InvalidLifecycleTransition {
                view_id,
                reason: "view does not have a deferred close in progress".into(),
            });
        }
        view.closing = false;
        view.closed = true;
        view.focused = false;
        view.hidden = true;
        view.pending_navigation = None;
        self.events.push_back(EngineEvent::ViewClosed { view_id });
        Ok(())
    }

    /// Control whether `SetWebLifecycleState(Frozen)` stays pending until
    /// [`FakeEngine::complete_deferred_freeze`] is called (for race tests).
    pub fn set_defer_freeze(&mut self, view_id: ViewId, deferred: bool) -> Result<(), EngineError> {
        let view = self.live_view_mut(view_id)?;
        view.defer_freeze = deferred;
        Ok(())
    }

    /// Deliver a previously deferred `Page.setWebLifecycleState("frozen")` reply,
    /// even if the view became visible in the meantime (simulating an async reply race).
    pub fn complete_deferred_freeze(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let view = self
            .views
            .get_mut(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        let Some(revision) = view.pending_freeze_revision.take() else {
            return Err(EngineError::InvalidLifecycleTransition {
                view_id,
                reason: "no deferred freeze pending".into(),
            });
        };
        view.lifecycle_state = WebLifecycleState::Frozen;
        let document_id = view.current_document_id;
        self.events
            .push_back(EngineEvent::WebLifecycleStateChanged {
                view_id,
                document_id,
                state: WebLifecycleState::Frozen,
                revision,
            });
        Ok(())
    }

    /// Commit an in-flight deferred/manual navigation on `view_id`, minting a
    /// brand-new [`DocumentId`].
    pub fn commit_pending_navigation(
        &mut self,
        view_id: ViewId,
    ) -> Result<NavigationCommit, EngineError> {
        let pending = {
            let view = self.live_view_mut(view_id)?;
            view.pending_navigation.take().ok_or_else(|| {
                EngineError::InvalidLifecycleTransition {
                    view_id,
                    reason: "no pending navigation to commit".into(),
                }
            })?
        };
        self.finish_commit(view_id, pending)
    }

    /// Fail an in-flight deferred/manual navigation on `view_id`.
    pub fn fail_pending_navigation(
        &mut self,
        view_id: ViewId,
        error_code: i32,
        reason: impl Into<String>,
    ) -> Result<(), EngineError> {
        let view = self.live_view_mut(view_id)?;
        let pending = view.pending_navigation.take().ok_or_else(|| {
            EngineError::InvalidLifecycleTransition {
                view_id,
                reason: "no pending navigation to fail".into(),
            }
        })?;
        let doc = view.current_document_id;
        self.events.push_back(EngineEvent::NavigationFailed {
            view_id,
            url: pending.url,
            error_code,
            reason: reason.into(),
        });
        self.events.push_back(EngineEvent::LoadingStateChanged {
            view_id,
            document_id: doc,
            is_loading: false,
        });
        Ok(())
    }

    /// Directly inject a committed navigation on `view_id` (e.g., page-initiated
    /// redirect or link click), always allocating a fresh [`DocumentId`] even if
    /// `url` matches the current URL.
    pub fn inject_navigation_commit(
        &mut self,
        view_id: ViewId,
        url: impl Into<String>,
        title: impl Into<String>,
        has_post_data: bool,
    ) -> Result<NavigationCommit, EngineError> {
        let url = url.into();
        let kind = {
            let view = self.live_view_mut(view_id)?;
            if view.current_entry().is_some_and(|e| e.url == url) {
                NavigationKind::SameUrl
            } else if view.history.is_empty() {
                NavigationKind::Initial
            } else {
                NavigationKind::Standard
            }
        };
        let pending = PendingNavigation {
            url,
            title: title.into(),
            kind,
            has_post_data,
            http_status: Some(200),
        };
        self.finish_commit(view_id, pending)
    }

    /// Inject a synthetic out-of-order / stale [`NavigationCommit`] carrying an
    /// explicit `stale_document_id` so consumers can be tested for rejecting
    /// stale document commits.
    pub fn inject_stale_navigation_commit(
        &mut self,
        view_id: ViewId,
        stale_document_id: DocumentId,
        url: impl Into<String>,
        title: impl Into<String>,
    ) {
        self.events
            .push_back(EngineEvent::NavigationCommitted(NavigationCommit {
                view_id,
                document_id: stale_document_id,
                url: url.into(),
                title: title.into(),
                kind: NavigationKind::Standard,
                is_main_frame: true,
                has_post_data: false,
                can_go_back: false,
                can_go_forward: false,
                http_status: Some(200),
            }));
    }

    /// Inject a renderer crash/exit for `view_id`. Clears the active document
    /// while leaving the view handle recoverable via [`Engine::reload`] or
    /// [`Engine::navigate`].
    pub fn inject_renderer_exit(
        &mut self,
        view_id: ViewId,
        reason: RendererExitReason,
    ) -> Result<(), EngineError> {
        let view = self.live_view_mut(view_id)?;
        let lost_doc = view.current_document_id.take();
        view.crashed = true;
        view.pending_navigation = None;
        view.lifecycle_state = WebLifecycleState::Active;
        view.activity_revision += 1;
        self.events.push_back(EngineEvent::RendererExited {
            view_id,
            document_id: lost_doc,
            reason,
        });
        Ok(())
    }

    /// Inject a catastrophic shared-host crash, closing all live views and
    /// bumping the host incarnation counter.
    pub fn inject_host_crash(&mut self) -> Vec<ViewId> {
        self.host_incarnation += 1;
        let mut affected = Vec::new();
        for view in self.views.values_mut() {
            if !view.closed {
                view.closed = true;
                view.closing = false;
                view.crashed = true;
                view.focused = false;
                view.hidden = true;
                view.current_document_id = None;
                view.pending_navigation = None;
                affected.push(view.view_id);
            }
        }
        self.events.push_back(EngineEvent::HostCrashed {
            incarnation: self.host_incarnation,
            affected_views: affected.clone(),
        });
        affected
    }

    /// Inject a media / WebRTC / PiP status change for `view_id`.
    pub fn inject_media_activity(
        &mut self,
        view_id: ViewId,
        audible: bool,
        webrtc_active: bool,
        pip_active: bool,
    ) -> Result<(), EngineError> {
        let _ = self.live_view_mut(view_id)?;
        self.events.push_back(EngineEvent::MediaActivityChanged {
            view_id,
            audible,
            webrtc_active,
            pip_active,
        });
        Ok(())
    }

    /// Inject a download start/completion signal for `view_id`.
    pub fn inject_download_state(
        &mut self,
        view_id: ViewId,
        download_id: u64,
        active: bool,
    ) -> Result<(), EngineError> {
        let _ = self.live_view_mut(view_id)?;
        self.events.push_back(EngineEvent::DownloadStateChanged {
            view_id,
            download_id,
            active,
        });
        Ok(())
    }

    /// Inject a generation-tagged editable/draft hint for `view_id`.
    pub fn inject_draft_hint(
        &mut self,
        view_id: ViewId,
        document_id: DocumentId,
        possibly_dirty: bool,
    ) -> Result<(), EngineError> {
        let _ = self.live_view_mut(view_id)?;
        self.events.push_back(EngineEvent::DraftHintChanged {
            view_id,
            document_id,
            possibly_dirty,
        });
        Ok(())
    }

    fn alloc_document_id(&mut self) -> DocumentId {
        let id = DocumentId::new(self.next_document_id);
        self.next_document_id += 1;
        id
    }

    fn live_view_mut(&mut self, view_id: ViewId) -> Result<&mut FakeView, EngineError> {
        let view = self
            .views
            .get_mut(&view_id)
            .ok_or(EngineError::UnknownView(view_id))?;
        if view.closed {
            return Err(EngineError::ViewClosed(view_id));
        }
        if view.closing {
            return Err(EngineError::ViewAlreadyClosing(view_id));
        }
        Ok(view)
    }

    fn start_navigation(
        &mut self,
        view_id: ViewId,
        url: String,
        default_kind: NavigationKind,
    ) -> Result<(), EngineError> {
        validate_url(&url)?;
        let (scripted, kind) = {
            let view = self.live_view_mut(view_id)?;
            let kind = match default_kind {
                NavigationKind::Standard if view.current_entry().is_some_and(|e| e.url == url) => {
                    NavigationKind::SameUrl
                }
                NavigationKind::Standard if view.history.is_empty() => NavigationKind::Initial,
                other => other,
            };
            let scripted = view.scripted_navigations.pop_front();
            (scripted, kind)
        };

        self.events.push_back(EngineEvent::NavigationStarted {
            view_id,
            url: url.clone(),
        });
        let cur_doc = self.views.get(&view_id).and_then(|v| v.current_document_id);
        self.events.push_back(EngineEvent::LoadingStateChanged {
            view_id,
            document_id: cur_doc,
            is_loading: true,
        });

        match scripted {
            Some(ScriptedNavigation::Commit {
                final_url,
                title,
                has_post_data,
                http_status,
            }) => {
                let (effective_url, effective_kind) = match final_url {
                    Some(redirected) if redirected != url => (redirected, NavigationKind::Redirect),
                    _ => (url, kind),
                };
                let pending = PendingNavigation {
                    url: effective_url,
                    title,
                    kind: effective_kind,
                    has_post_data,
                    http_status,
                };
                self.finish_commit(view_id, pending)?;
            }
            Some(ScriptedNavigation::Fail { error_code, reason }) => {
                self.events.push_back(EngineEvent::NavigationFailed {
                    view_id,
                    url,
                    error_code,
                    reason,
                });
                self.events.push_back(EngineEvent::LoadingStateChanged {
                    view_id,
                    document_id: cur_doc,
                    is_loading: false,
                });
            }
            Some(ScriptedNavigation::Defer {
                title,
                has_post_data,
                http_status,
            }) => {
                let view = self.live_view_mut(view_id)?;
                view.pending_navigation = Some(PendingNavigation {
                    url,
                    title,
                    kind,
                    has_post_data,
                    http_status,
                });
            }
            None => {
                let pending = PendingNavigation {
                    title: default_title_for_url(&url),
                    url,
                    kind,
                    has_post_data: false,
                    http_status: Some(200),
                };
                match self.commit_mode {
                    NavigationCommitMode::Immediate => {
                        self.finish_commit(view_id, pending)?;
                    }
                    NavigationCommitMode::Manual => {
                        let view = self.live_view_mut(view_id)?;
                        view.pending_navigation = Some(pending);
                    }
                }
            }
        }
        Ok(())
    }

    fn finish_commit(
        &mut self,
        view_id: ViewId,
        pending: PendingNavigation,
    ) -> Result<NavigationCommit, EngineError> {
        let document_id = self.alloc_document_id();
        let view = self.live_view_mut(view_id)?;
        view.crashed = false;
        view.current_document_id = Some(document_id);

        match pending.kind {
            NavigationKind::Reload => {
                if let Some(idx) = view.history_index {
                    if let Some(entry) = view.history.get_mut(idx) {
                        entry.url = pending.url.clone();
                        entry.title = pending.title.clone();
                        entry.has_post_data = pending.has_post_data;
                        entry.http_status = pending.http_status;
                    }
                } else {
                    view.history.push(HistoryEntry {
                        url: pending.url.clone(),
                        title: pending.title.clone(),
                        has_post_data: pending.has_post_data,
                        http_status: pending.http_status,
                    });
                    view.history_index = Some(0);
                }
            }
            NavigationKind::HistoryTraversal => {
                // History index was already updated by go_back / go_forward.
            }
            NavigationKind::Initial
            | NavigationKind::Standard
            | NavigationKind::SameUrl
            | NavigationKind::Redirect => {
                if let Some(idx) = view.history_index {
                    view.history.truncate(idx + 1);
                }
                view.history.push(HistoryEntry {
                    url: pending.url.clone(),
                    title: pending.title.clone(),
                    has_post_data: pending.has_post_data,
                    http_status: pending.http_status,
                });
                view.history_index = Some(view.history.len() - 1);
            }
        }

        let commit = NavigationCommit {
            view_id,
            document_id,
            url: pending.url,
            title: pending.title,
            kind: pending.kind,
            is_main_frame: true,
            has_post_data: pending.has_post_data,
            can_go_back: view.can_go_back(),
            can_go_forward: view.can_go_forward(),
            http_status: pending.http_status,
        };
        self.events
            .push_back(EngineEvent::NavigationCommitted(commit.clone()));
        self.events.push_back(EngineEvent::LoadingStateChanged {
            view_id,
            document_id: Some(document_id),
            is_loading: false,
        });
        Ok(commit)
    }

    fn finalize_close(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let defer = {
            let view = self
                .views
                .get_mut(&view_id)
                .ok_or(EngineError::UnknownView(view_id))?;
            view.awaiting_before_unload = false;
            view.closing = true;
            view.pending_navigation = None;
            view.defer_close
        };
        self.events.push_back(EngineEvent::ViewClosing { view_id });
        if !defer {
            let view = self
                .views
                .get_mut(&view_id)
                .ok_or(EngineError::UnknownView(view_id))?;
            view.closing = false;
            view.closed = true;
            view.focused = false;
            view.hidden = true;
            self.events.push_back(EngineEvent::ViewClosed { view_id });
        }
        Ok(())
    }
}

impl Engine for FakeEngine {
    fn capabilities(&self) -> EngineCapabilities {
        self.capabilities
    }

    fn create_context(&mut self, spec: ContextSpec) -> Result<ContextId, EngineError> {
        let context_id = ContextId::new(self.next_context_id);
        self.next_context_id += 1;
        self.contexts.insert(context_id, spec.clone());
        self.commands
            .push(RecordedCommand::CreateContext { spec, context_id });
        Ok(context_id)
    }

    fn destroy_context(&mut self, context_id: ContextId) -> Result<(), EngineError> {
        if !self.contexts.contains_key(&context_id) {
            return Err(EngineError::UnknownContext(context_id));
        }
        let active_views = self
            .views
            .values()
            .filter(|v| v.context_id == context_id && !v.closed)
            .count();
        if active_views > 0 {
            return Err(EngineError::ContextHasActiveViews {
                context_id,
                active_views,
            });
        }
        self.contexts.remove(&context_id);
        self.commands
            .push(RecordedCommand::DestroyContext { context_id });
        Ok(())
    }

    fn create_view(&mut self, spec: CreateViewSpec) -> Result<ViewId, EngineError> {
        if !self.contexts.contains_key(&spec.context_id) {
            return Err(EngineError::UnknownContext(spec.context_id));
        }
        if let Some(url) = &spec.initial_url {
            validate_url(url)?;
        }
        let view_id = ViewId::new(self.next_view_id);
        self.next_view_id += 1;
        let view = FakeView {
            view_id,
            context_id: spec.context_id,
            hidden: spec.initially_hidden,
            focused: false,
            lifecycle_state: WebLifecycleState::Active,
            current_document_id: None,
            history: Vec::new(),
            history_index: None,
            activity_revision: 1,
            frame_rate: 60,
            geometry: spec.geometry,
            pending_navigation: None,
            scripted_navigations: VecDeque::new(),
            before_unload_armed: false,
            awaiting_before_unload: false,
            defer_close: false,
            defer_freeze: false,
            pending_freeze_revision: None,
            closing: false,
            closed: false,
            crashed: false,
        };
        self.views.insert(view_id, view);
        self.commands.push(RecordedCommand::CreateView {
            spec: spec.clone(),
            view_id,
        });
        self.events.push_back(EngineEvent::ViewCreated {
            view_id,
            context_id: spec.context_id,
        });
        if let Some(url) = spec.initial_url {
            self.start_navigation(view_id, url, NavigationKind::Initial)?;
        }
        Ok(view_id)
    }

    fn navigate(&mut self, view_id: ViewId, url: &str) -> Result<(), EngineError> {
        validate_url(url)?;
        let _ = self.live_view_mut(view_id)?;
        self.commands.push(RecordedCommand::Navigate {
            view_id,
            url: url.to_owned(),
        });
        self.start_navigation(view_id, url.to_owned(), NavigationKind::Standard)
    }

    fn reload(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let url = {
            let view = self.live_view_mut(view_id)?;
            view.current_entry().map(|e| e.url.clone()).ok_or_else(|| {
                EngineError::InvalidLifecycleTransition {
                    view_id,
                    reason: "cannot reload view with no committed URL".into(),
                }
            })?
        };
        self.commands.push(RecordedCommand::Reload { view_id });
        self.start_navigation(view_id, url, NavigationKind::Reload)
    }

    fn go_back(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let target = {
            let view = self.live_view_mut(view_id)?;
            let Some(idx) = view.history_index.filter(|&i| i > 0) else {
                return Err(EngineError::HistoryUnavailable {
                    view_id,
                    direction: "back",
                });
            };
            view.history_index = Some(idx - 1);
            view.history[idx - 1].clone()
        };
        self.commands.push(RecordedCommand::GoBack { view_id });
        let pending = PendingNavigation {
            url: target.url,
            title: target.title,
            kind: NavigationKind::HistoryTraversal,
            has_post_data: target.has_post_data,
            http_status: target.http_status,
        };
        self.finish_commit(view_id, pending)?;
        Ok(())
    }

    fn go_forward(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let target = {
            let view = self.live_view_mut(view_id)?;
            let Some(idx) = view.history_index.filter(|&i| i + 1 < view.history.len()) else {
                return Err(EngineError::HistoryUnavailable {
                    view_id,
                    direction: "forward",
                });
            };
            view.history_index = Some(idx + 1);
            view.history[idx + 1].clone()
        };
        self.commands.push(RecordedCommand::GoForward { view_id });
        let pending = PendingNavigation {
            url: target.url,
            title: target.title,
            kind: NavigationKind::HistoryTraversal,
            has_post_data: target.has_post_data,
            http_status: target.http_status,
        };
        self.finish_commit(view_id, pending)?;
        Ok(())
    }

    fn stop_load(&mut self, view_id: ViewId) -> Result<(), EngineError> {
        let doc = {
            let view = self.live_view_mut(view_id)?;
            view.pending_navigation = None;
            view.current_document_id
        };
        self.commands.push(RecordedCommand::StopLoad { view_id });
        self.events.push_back(EngineEvent::LoadingStateChanged {
            view_id,
            document_id: doc,
            is_loading: false,
        });
        Ok(())
    }

    fn apply_lifecycle_op(
        &mut self,
        view_id: ViewId,
        op: TabLifecycleOp,
    ) -> Result<(), EngineError> {
        self.commands
            .push(RecordedCommand::LifecycleOp { view_id, op });
        match op {
            TabLifecycleOp::Show => {
                let view = self.live_view_mut(view_id)?;
                view.hidden = false;
                self.events.push_back(EngineEvent::VisibilityChanged {
                    view_id,
                    hidden: false,
                });
                Ok(())
            }
            TabLifecycleOp::Hide => {
                let view = self.live_view_mut(view_id)?;
                view.focused = false;
                view.hidden = true;
                self.events.push_back(EngineEvent::VisibilityChanged {
                    view_id,
                    hidden: true,
                });
                Ok(())
            }
            TabLifecycleOp::SetFocus(focused) => {
                let view = self.live_view_mut(view_id)?;
                if focused && view.hidden {
                    return Err(EngineError::InvalidLifecycleTransition {
                        view_id,
                        reason: "cannot focus a hidden view".into(),
                    });
                }
                view.focused = focused;
                Ok(())
            }
            TabLifecycleOp::SetWebLifecycleState {
                state,
                expected_revision,
            } => {
                if !self.capabilities.supports_web_lifecycle_freeze {
                    return Err(EngineError::Unsupported(
                        "Page.setWebLifecycleState is disabled".into(),
                    ));
                }
                let view = self.live_view_mut(view_id)?;
                if expected_revision != view.activity_revision {
                    let current_revision = view.activity_revision;
                    self.events
                        .push_back(EngineEvent::LifecycleOpRejectedStale {
                            view_id,
                            op,
                            current_revision,
                        });
                    return Err(EngineError::StaleActivityRevision {
                        view_id,
                        command_revision: expected_revision,
                        current_revision,
                    });
                }
                match state {
                    WebLifecycleState::Frozen => {
                        if !view.hidden {
                            return Err(EngineError::InvalidLifecycleTransition {
                                view_id,
                                reason:
                                    "Page.setWebLifecycleState(\"frozen\") requires a hidden view"
                                        .into(),
                            });
                        }
                        if view.defer_freeze {
                            view.pending_freeze_revision = Some(expected_revision);
                        } else {
                            view.lifecycle_state = WebLifecycleState::Frozen;
                            let doc = view.current_document_id;
                            self.events
                                .push_back(EngineEvent::WebLifecycleStateChanged {
                                    view_id,
                                    document_id: doc,
                                    state: WebLifecycleState::Frozen,
                                    revision: expected_revision,
                                });
                        }
                    }
                    WebLifecycleState::Active => {
                        view.pending_freeze_revision = None;
                        view.lifecycle_state = WebLifecycleState::Active;
                        let doc = view.current_document_id;
                        self.events
                            .push_back(EngineEvent::WebLifecycleStateChanged {
                                view_id,
                                document_id: doc,
                                state: WebLifecycleState::Active,
                                revision: expected_revision,
                            });
                    }
                }
                Ok(())
            }
            TabLifecycleOp::Close {
                mode,
                expected_revision,
            } => {
                let (current_revision, before_unload_armed, hidden, doc) = {
                    let view = self.live_view_mut(view_id)?;
                    (
                        view.activity_revision,
                        view.before_unload_armed,
                        view.hidden,
                        view.current_document_id,
                    )
                };
                if mode == CloseMode::Cooperative {
                    if !self.capabilities.supports_cooperative_close {
                        return Err(EngineError::Unsupported(
                            "cooperative CloseBrowser(false) is disabled".into(),
                        ));
                    }
                    if expected_revision != current_revision {
                        self.events
                            .push_back(EngineEvent::LifecycleOpRejectedStale {
                                view_id,
                                op,
                                current_revision,
                            });
                        return Err(EngineError::StaleActivityRevision {
                            view_id,
                            command_revision: expected_revision,
                            current_revision,
                        });
                    }
                    if before_unload_armed {
                        self.events.push_back(EngineEvent::BeforeUnloadRequested {
                            view_id,
                            document_id: doc,
                            is_reload: false,
                        });
                        if hidden && self.auto_cancel_background_before_unload {
                            self.events.push_back(EngineEvent::BeforeUnloadCancelled {
                                view_id,
                                document_id: doc,
                            });
                        } else {
                            let view = self.live_view_mut(view_id)?;
                            view.awaiting_before_unload = true;
                        }
                        return Ok(());
                    }
                }
                self.finalize_close(view_id)
            }
            TabLifecycleOp::SetFrameRate(fps) => {
                let view = self.live_view_mut(view_id)?;
                view.frame_rate = if fps == 0 { 30 } else { fps.clamp(1, 240) };
                Ok(())
            }
            TabLifecycleOp::Resize(geometry) => {
                let view = self.live_view_mut(view_id)?;
                view.geometry = geometry;
                Ok(())
            }
        }
    }

    fn bump_activity_revision(&mut self, view_id: ViewId) -> Result<u64, EngineError> {
        let view = self.live_view_mut(view_id)?;
        view.activity_revision += 1;
        let rev = view.activity_revision;
        self.commands.push(RecordedCommand::BumpActivityRevision {
            view_id,
            new_revision: rev,
        });
        Ok(rev)
    }

    fn respond_before_unload(
        &mut self,
        view_id: ViewId,
        decision: BeforeUnloadDecision,
    ) -> Result<(), EngineError> {
        let doc = {
            let view = self.live_view_mut(view_id)?;
            if !view.awaiting_before_unload {
                return Err(EngineError::NoPendingBeforeUnload(view_id));
            }
            view.awaiting_before_unload = false;
            view.current_document_id
        };
        self.commands
            .push(RecordedCommand::RespondBeforeUnload { view_id, decision });
        match decision {
            BeforeUnloadDecision::CancelAndProtect => {
                self.events.push_back(EngineEvent::BeforeUnloadCancelled {
                    view_id,
                    document_id: doc,
                });
                Ok(())
            }
            BeforeUnloadDecision::Proceed => self.finalize_close(view_id),
        }
    }

    fn send_input(
        &mut self,
        view_id: ViewId,
        document_id: DocumentId,
        input: InputEvent,
    ) -> Result<(), EngineError> {
        let view = self.live_view_mut(view_id)?;
        if view.current_document_id != Some(document_id) {
            return Err(EngineError::StaleDocument {
                view_id,
                expected: document_id,
                actual: view.current_document_id,
            });
        }
        view.activity_revision += 1;
        self.commands.push(RecordedCommand::SendInput {
            view_id,
            document_id,
            input,
        });
        Ok(())
    }

    fn drain_events(&mut self) -> Vec<EngineEvent> {
        self.events.drain(..).collect()
    }
}

fn validate_url(url: &str) -> Result<(), EngineError> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || !trimmed.contains("://")
            && !trimmed.starts_with("about:")
            && !trimmed.starts_with("data:")
            && !trimmed.starts_with("blob:")
    {
        return Err(EngineError::InvalidUrl(url.to_owned()));
    }
    Ok(())
}

fn default_title_for_url(url: &str) -> String {
    if let Some(rest) = url.split_once("://").map(|(_, r)| r) {
        let host = rest.split('/').next().unwrap_or(rest);
        if !host.is_empty() {
            return host.to_owned();
        }
    }
    url.to_owned()
}
