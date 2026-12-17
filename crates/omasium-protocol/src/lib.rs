//! Versioned, graphics-free action protocol and unified catalog for Omasium.
//!
//! Shared across the GPUI shell, CLI, local IPC broker, Lua host, and optional
//! MCP adapter so shortcuts, command palette entries, CLI verbs, and Lua
//! bindings all resolve against one canonical catalog (`docs/cli.md`).

pub mod catalog;
pub mod discovery;
pub mod types;

pub use catalog::ActionCatalog;
pub use discovery::{
    CoverageReport, UncoveredAction, coverage_report, describe_action, list_actions,
};
pub use types::{
    ActionAvailability, ActionDomain, ActionError, ActionId, ActionIdError, ActionRequest,
    ActionResponse, ActionSpec, ActionStatus, ApprovalMode, AuthorityRequirement,
    CapabilitiesReport, ConfirmationRule, EXIT_DENIED, EXIT_DISCONNECTED, EXIT_INVALID_REQUEST,
    EXIT_OK, EXIT_PENDING_DECISION, EXIT_STALE_TARGET, EXIT_TIMEOUT, EXIT_UNSUPPORTED,
    EventEnvelope, PROTOCOL_VERSION, ParamSpec, ParamType, PrivateWindowPolicy,
    SessionCapabilities, TargetKind, TargetRef,
};
