//! The typed [`Engine`] contract implemented by both real CEF backends and
//! the deterministic [`crate::FakeEngine`].

use crate::types::{
    BeforeUnloadDecision, ContextId, ContextSpec, CreateViewSpec, DocumentId, EngineCapabilities,
    EngineError, EngineEvent, InputEvent, TabLifecycleOp, ViewId,
};

/// Typed browser engine boundary with zero CEF or native platform handles.
///
/// `omasium-core` interacts strictly through this trait so the entire browser
/// state machine, lifecycle controller, and organization engine can be tested
/// headlessly against [`crate::FakeEngine`].
pub trait Engine {
    /// Report engine capabilities independently of user or session grants.
    fn capabilities(&self) -> EngineCapabilities;

    /// Create a request context bound to a profile and isolation kind.
    fn create_context(&mut self, spec: ContextSpec) -> Result<ContextId, EngineError>;

    /// Destroy an idle request context with no remaining live views.
    fn destroy_context(&mut self, context_id: ContextId) -> Result<(), EngineError>;

    /// Create a new live browser view inside `spec.context_id`.
    fn create_view(&mut self, spec: CreateViewSpec) -> Result<ViewId, EngineError>;

    /// Start navigating a live view to `url`.
    fn navigate(&mut self, view_id: ViewId, url: &str) -> Result<(), EngineError>;

    /// Reload the view's current URL, producing a fresh [`DocumentId`] on commit.
    fn reload(&mut self, view_id: ViewId) -> Result<(), EngineError>;

    /// Navigate backward in the live view's history stack.
    fn go_back(&mut self, view_id: ViewId) -> Result<(), EngineError>;

    /// Navigate forward in the live view's history stack.
    fn go_forward(&mut self, view_id: ViewId) -> Result<(), EngineError>;

    /// Stop an in-flight navigation on a live view.
    fn stop_load(&mut self, view_id: ViewId) -> Result<(), EngineError>;

    /// Apply a typed lifecycle operation (visibility, focus, freeze/thaw,
    /// cooperative or forced close, cadence, geometry).
    fn apply_lifecycle_op(
        &mut self,
        view_id: ViewId,
        op: TabLifecycleOp,
    ) -> Result<(), EngineError>;

    /// Advance the view's activity revision to invalidate stale in-flight
    /// background lifecycle commands.
    fn bump_activity_revision(&mut self, view_id: ViewId) -> Result<u64, EngineError>;

    /// Resolve a pending `BeforeUnloadRequested` prompt on `view_id`.
    fn respond_before_unload(
        &mut self,
        view_id: ViewId,
        decision: BeforeUnloadDecision,
    ) -> Result<(), EngineError>;

    /// Dispatch page input scoped to an expected [`DocumentId`].
    ///
    /// Implementations MUST reject input targeting a superseded document.
    fn send_input(
        &mut self,
        view_id: ViewId,
        document_id: DocumentId,
        input: InputEvent,
    ) -> Result<(), EngineError>;

    /// Drain all queued [`EngineEvent`] values in FIFO order.
    fn drain_events(&mut self) -> Vec<EngineEvent>;
}
