//! Typed errors for `omasium-vault` (`BWB-1676`, `docs/auth-extensions.md`).

use omasium_protocol::ActionStatus;
use thiserror::Error;

/// Errors returned by `omasium-vault` origin matching, backend adapters, and policy checks.
#[derive(Debug, Error)]
pub enum VaultError {
    /// Vault operations are strictly human-owner only; agents, loans, and organize grants are denied.
    #[error("vault access is strictly owner-only; caller kind '{caller_kind}' is denied")]
    OwnerOnlyDenied { caller_kind: String },

    /// Vault autofill is disabled by default in Private windows unless explicitly opted in.
    #[error("vault autofill is disabled in Private windows without explicit opt-in")]
    PrivateWindowDisabled,

    /// Committed URL/origin is invalid, opaque, or uses an unsupported scheme.
    #[error("invalid committed origin '{raw}': {reason}")]
    InvalidOrigin { raw: String, reason: String },

    /// Configured vault backend is `off`.
    #[error("vault backend is disabled (`vault.backend = \"off\"`)")]
    BackendDisabled,

    /// Local vault CLI or socket is unavailable on this host.
    #[error("vault backend '{backend}' is unavailable: {detail}")]
    BackendUnavailable { backend: String, detail: String },

    /// Local vault backend is installed but currently locked.
    #[error("vault backend '{backend}' is locked; unlock it interactively before autofill")]
    BackendLocked { backend: String },

    /// Local CLI subprocess returned an error or failed to spawn.
    #[error("vault helper '{program}' failed: {detail}")]
    CommandFailed { program: String, detail: String },

    /// Local CLI/socket returned malformed data.
    #[error("failed to parse output from vault backend '{backend}': {detail}")]
    ParseError { backend: String, detail: String },

    /// Requested credential item ID was not found in the vault backend.
    #[error("vault item '{item_id}' not found")]
    ItemNotFound { item_id: String },
}

impl VaultError {
    /// Map a vault error to its stable protocol [`ActionStatus`].
    #[must_use]
    pub const fn to_action_status(&self) -> ActionStatus {
        match self {
            Self::OwnerOnlyDenied { .. }
            | Self::PrivateWindowDisabled
            | Self::BackendLocked { .. } => ActionStatus::Denied,
            Self::InvalidOrigin { .. } | Self::BackendDisabled => ActionStatus::Unsupported,
            Self::ItemNotFound { .. } => ActionStatus::StaleTarget,
            Self::BackendUnavailable { .. }
            | Self::CommandFailed { .. }
            | Self::ParseError { .. } => ActionStatus::Disconnected,
        }
    }
}
