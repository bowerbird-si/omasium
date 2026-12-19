//! Typed errors, cancellation tokens, and protocol status mappings for
//! `omasium-automation`.

use omasium_protocol::ActionStatus;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

/// One of the 5 Playwright-grade actionability checks enforced before
/// pointer/input actions (`docs/cli.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionabilityCheck {
    /// Target element exists in its target frame and current document revision.
    Attached,
    /// Target has a non-empty bounding box and is not hidden by CSS (`display:none`,
    /// `visibility:hidden`, `opacity:0`) or `aria-hidden`.
    Visible,
    /// Target maintained an identical bounding box across 2 consecutive frames.
    Stable,
    /// Target is not `disabled` or `aria-disabled="true"`.
    Enabled,
    /// Hit-test at the target action point lands on the target element or a descendant
    /// (not occluded by a sticky header, modal, or overlay).
    ReceivesEvents,
}

impl fmt::Display for ActionabilityCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Attached => f.write_str("attached"),
            Self::Visible => f.write_str("visible"),
            Self::Stable => f.write_str("stable"),
            Self::Enabled => f.write_str("enabled"),
            Self::ReceivesEvents => f.write_str("receives_events"),
        }
    }
}

/// Summary of an ambiguous locator match candidate returned in strict mode,
/// mirroring Playwright's strict-mode diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateSummary {
    pub node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<String>,
    pub role: String,
    pub name: String,
    pub frame_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_url: Option<String>,
    #[serde(default)]
    pub in_shadow_dom: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default)]
    pub text_preview: String,
}

impl fmt::Display for CandidateSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ref_part = self
            .ref_id
            .as_deref()
            .map(|r| format!(" [{r}]"))
            .unwrap_or_default();
        let shadow_part = if self.in_shadow_dom {
            " (shadow-dom)"
        } else {
            ""
        };
        write!(
            f,
            "role={} name={:?}{} frame={}{}",
            self.role, self.name, ref_part, self.frame_id, shadow_part
        )
    }
}

/// Reason an in-flight wait, action, or Lua workflow was cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    /// Explicit cancellation requested by the caller.
    UserCancelled,
    /// Human operator pressed takeover (`Alt+T`) and reclaimed the tab.
    HumanTakeover,
    /// Session, pairing token, or grant was revoked.
    SessionRevoked,
    /// Browser entered an automatic or manual Private Step (password/passkey/2FA).
    PrivateStep,
    /// Operation wall-clock deadline elapsed.
    DeadlineExceeded,
}

impl fmt::Display for CancelReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UserCancelled => f.write_str("user_cancelled"),
            Self::HumanTakeover => f.write_str("human_takeover"),
            Self::SessionRevoked => f.write_str("session_revoked"),
            Self::PrivateStep => f.write_str("private_step"),
            Self::DeadlineExceeded => f.write_str("deadline_exceeded"),
        }
    }
}

/// Thread-safe, lock-free-checked cancellation token shared across waits,
/// actionability retries, route callbacks, and the Lua 5.4 instruction hook.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    reason: Arc<Mutex<Option<CancelReason>>>,
}

impl CancelToken {
    /// Create a fresh active (non-cancelled) token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Trigger immediate cancellation with `reason`. Preserves the first reason
    /// recorded if cancelled more than once.
    pub fn cancel(&self, reason: CancelReason) {
        if let Ok(mut guard) = self.reason.lock()
            && guard.is_none()
        {
            *guard = Some(reason);
        }
        self.cancelled.store(true, Ordering::Release);
    }

    /// Convenience helper for `Alt+T` human takeover.
    pub fn trigger_takeover(&self) {
        self.cancel(CancelReason::HumanTakeover);
    }

    /// Convenience helper for grant/session revocation.
    pub fn trigger_revocation(&self) {
        self.cancel(CancelReason::SessionRevoked);
    }

    /// Convenience helper for Private Step suspension.
    pub fn trigger_private_step(&self) {
        self.cancel(CancelReason::PrivateStep);
    }

    /// Lock-free check whether cancellation has been signalled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Return the recorded cancellation reason, if cancelled.
    #[must_use]
    pub fn reason(&self) -> Option<CancelReason> {
        if !self.is_cancelled() {
            return None;
        }
        self.reason
            .lock()
            .ok()
            .and_then(|g| *g)
            .or(Some(CancelReason::UserCancelled))
    }

    /// Fail fast with [`AutomationError::Cancelled`] if cancelled.
    pub fn check(&self) -> Result<(), AutomationError> {
        if let Some(reason) = self.reason() {
            return Err(AutomationError::Cancelled { reason });
        }
        Ok(())
    }
}

/// Errors returned by the gated dev-profile CDP bridge guard (`dev_cdp.rs`).
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DevCdpError {
    /// Attempted to attach CDP to `Main`, an ordinary human profile, or a `Private` window.
    #[error(
        "dev CDP requires a dedicated disposable dev profile (rejected '{profile_name}': {reason})"
    )]
    DisposableDevProfileRequired {
        profile_name: String,
        reason: String,
    },
    /// Attempted to open a dev CDP session without an explicit dev automation grant.
    #[error("dev CDP session requires explicit development automation authorization")]
    ExplicitDevGrantRequired,
    /// Attempted to bind CDP to a non-loopback or public address (e.g. `0.0.0.0`).
    #[error("insecure dev CDP bind address '{addr}': {reason}")]
    InsecureBindAddress { addr: String, reason: String },
    /// Unix socket permissions were wider than owner-only `0600`.
    #[error("insecure dev CDP Unix socket mode 0o{mode:o}: must be owner-only 0o600")]
    InsecureSocketPermissions { mode: u32 },
    /// Attempted to use a loopback TCP endpoint without bearer token authentication.
    #[error("unauthenticated dev CDP TCP endpoint is forbidden")]
    UnauthenticatedTcpForbidden,
    /// The dev CDP session was revoked or has expired.
    #[error("dev CDP session '{session_id}' has been revoked or expired")]
    SessionRevoked { session_id: String },
    /// Presented bearer token did not match the session's secret in constant time.
    #[error("invalid dev CDP bearer token")]
    InvalidToken,
    /// Random number generator error while minting a session secret.
    #[error("failed to mint cryptographic dev CDP token: {0}")]
    Rng(String),
}

/// Unified error type for `omasium-automation`.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum AutomationError {
    #[error("invalid locator expression: {0}")]
    InvalidLocator(String),

    #[error("locator '{locator}' matched 0 elements")]
    NotFound { locator: String },

    #[error("strict mode violation: locator '{locator}' resolved to {} elements:\n{}", candidates.len(), format_candidates(candidates))]
    AmbiguousMatch {
        locator: String,
        candidates: Vec<CandidateSummary>,
    },

    #[error("snapshot ref '{0}' is no longer available. Request a new page.snapshot for this tab")]
    DetachedSnapshotRef(String),

    #[error(
        "stale snapshot ref '{ref_id}': captured at document revision {expected_revision}, current revision is {current_revision}"
    )]
    StaleSnapshotRef {
        ref_id: String,
        expected_revision: u64,
        current_revision: u64,
    },

    #[error(
        "stale document target: expected revision {expected_revision}, current revision is {current_revision}"
    )]
    StaleDocument {
        expected_revision: u64,
        current_revision: u64,
    },

    #[error("unknown tab '{0}'")]
    UnknownTab(String),

    #[error("unknown frame '{0}'")]
    UnknownFrame(String),

    #[error("actionability check '{check}' failed for '{locator}': {reason}")]
    ActionabilityFailed {
        check: ActionabilityCheck,
        locator: String,
        reason: String,
    },

    #[error("timeout after {elapsed_ms}ms during {operation}{}", format_timeout_suffix(*failing_check, last_reason))]
    Timeout {
        operation: String,
        failing_check: Option<ActionabilityCheck>,
        elapsed_ms: u64,
        last_reason: String,
    },

    #[error("operation cancelled ({reason})")]
    Cancelled { reason: CancelReason },

    #[error("permission denied [{code}]: {message}")]
    PermissionDenied { code: String, message: String },

    #[error("page:eval strictly denied: {0}")]
    DevEvalDenied(String),

    #[error("Private windows and tabs are strictly inaccessible to this automation session")]
    PrivateWindowForbidden,

    #[error("action requires human decision [{decision_id}]: {reason}")]
    PendingDecision { decision_id: String, reason: String },

    #[error("invalid route pattern '{pattern}': {reason}")]
    InvalidRoutePattern { pattern: String, reason: String },

    #[error("Lua syntax error: {0}")]
    LuaSyntax(String),

    #[error("Lua runtime error: {0}")]
    LuaRuntime(String),

    #[error("Lua sandbox violation: {0}")]
    LuaSandboxViolation(String),

    #[error("Lua resource limit exceeded: {0}")]
    LuaResourceLimit(String),

    #[error("dev CDP guard error: {0}")]
    DevCdp(#[from] DevCdpError),

    #[error("markdown extraction failed: {0}")]
    Extract(String),

    #[error(
        "{0} may remove selected items. To clear just the draft, use page.fill with an empty value and inspect page.snapshot"
    )]
    SelectionAtRisk(String),

    #[error(
        "The requested text could not be confirmed after one input attempt. Inspect the field before retrying"
    )]
    InputNotConfirmed,

    #[error(
        "The widget changed its selected items while editing. Inspect the form before continuing"
    )]
    SelectionChanged,

    #[error("unsupported automation operation: {0}")]
    Unsupported(String),

    #[error("I/O error: {0}")]
    Io(String),

    #[error("serialization error: {0}")]
    Serialization(String),
}

impl AutomationError {
    /// Map this automation error to the canonical `omasium-protocol` [`ActionStatus`].
    #[must_use]
    pub const fn to_action_status(&self) -> ActionStatus {
        match self {
            Self::Timeout { .. }
            | Self::Cancelled {
                reason: CancelReason::DeadlineExceeded,
            } => ActionStatus::Timeout,
            Self::StaleSnapshotRef { .. }
            | Self::DetachedSnapshotRef(_)
            | Self::StaleDocument { .. }
            | Self::UnknownTab(_)
            | Self::UnknownFrame(_)
            | Self::NotFound { .. }
            | Self::AmbiguousMatch { .. } => ActionStatus::StaleTarget,
            Self::PermissionDenied { .. }
            | Self::DevEvalDenied(_)
            | Self::PrivateWindowForbidden
            | Self::LuaSandboxViolation(_)
            | Self::DevCdp(_)
            | Self::Cancelled {
                reason:
                    CancelReason::HumanTakeover
                    | CancelReason::SessionRevoked
                    | CancelReason::PrivateStep,
            } => ActionStatus::Denied,
            Self::PendingDecision { .. } => ActionStatus::PendingDecision,
            Self::Cancelled {
                reason: CancelReason::UserCancelled,
            } => ActionStatus::Disconnected,
            Self::InvalidLocator(_)
            | Self::SelectionAtRisk(_)
            | Self::InputNotConfirmed
            | Self::SelectionChanged
            | Self::ActionabilityFailed { .. }
            | Self::InvalidRoutePattern { .. }
            | Self::LuaSyntax(_)
            | Self::LuaRuntime(_)
            | Self::LuaResourceLimit(_)
            | Self::Extract(_)
            | Self::Unsupported(_)
            | Self::Io(_)
            | Self::Serialization(_) => ActionStatus::Unsupported,
        }
    }
}

fn format_candidates(candidates: &[CandidateSummary]) -> String {
    candidates
        .iter()
        .enumerate()
        .map(|(i, c)| format!("  {}. {c}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_timeout_suffix(failing_check: Option<ActionabilityCheck>, last_reason: &str) -> String {
    match (failing_check, last_reason.is_empty()) {
        (Some(check), false) => format!(" (last failing check: {check}: {last_reason})"),
        (Some(check), true) => format!(" (last failing check: {check})"),
        (None, false) => format!(" ({last_reason})"),
        (None, true) => String::new(),
    }
}
