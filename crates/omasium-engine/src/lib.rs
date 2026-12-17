//! Typed Rust browser engine contract and deterministic [`FakeEngine`].
//!
//! Public types in this crate intentionally contain zero CEF handles or
//! graphics/platform dependencies so `omasium-core` and higher layers remain
//! pure Rust and headlessly testable.

pub mod contract;
pub mod fake;
pub mod types;
pub mod ulid;

pub use contract::Engine;
pub use fake::{
    FakeEngine, FakeViewSnapshot, NavigationCommitMode, RecordedCommand, ScriptedNavigation,
};
pub use types::{
    BeforeUnloadDecision, CloseMode, ContextId, ContextKind, ContextSpec, CreateViewSpec,
    DocumentId, EngineCapabilities, EngineError, EngineEvent, InputEvent, NavigationCommit,
    NavigationKind, ProfileId, RendererExitReason, TabLifecycleOp, ViewId, ViewportGeometry,
    WebLifecycleState,
};
pub use ulid::{Ulid, UlidError, UlidGenerator};
