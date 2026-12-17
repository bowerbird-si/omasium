//! Explicit owner pairing tokens, scoped caller identities, and pending
//! human-decision records (`docs/cli.md` "Who can do what").

use crate::error::BrokerError;
use omasium_core::{ProfileId, TabId, WindowId, WorkspaceId};
use omasium_engine::DocumentId;
use omasium_protocol::{ActionId, TargetRef};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// Generate a cryptographically random 32-byte prefixed bearer secret.
pub(crate) fn mint_secret(prefix: &str) -> Result<String, BrokerError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| BrokerError::Rng(e.to_string()))?;
    Ok(format!("{prefix}_{}", hex::encode(bytes)))
}

/// Constant-time equality check over byte slices to avoid token timing leaks.
#[must_use]
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Cryptographically random owner pairing token issued explicitly by the broker.
///
/// No client process can claim owner status with a CLI flag: only an active,
/// unrevoked [`PairingToken`] issued by the broker authenticates an `Owner` session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PairingToken(String);

impl PairingToken {
    /// Mint a fresh random owner pairing token (`omap_<64 hex>`).
    pub fn generate() -> Result<Self, BrokerError> {
        mint_secret("omap").map(Self)
    }

    /// Wrap a token string presented over the wire or loaded by a client.
    #[must_use]
    pub fn from_raw(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// Access the raw bearer string for wire authentication.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Constant-time comparison against another token string.
    #[must_use]
    pub fn matches(&self, other: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), other.as_bytes())
    }
}

impl fmt::Debug for PairingToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingToken([REDACTED])")
    }
}

/// Scoped revocable bearer token issued for an [`CallerIdentity::OrganizeGrant`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GrantToken(String);

impl GrantToken {
    pub fn generate() -> Result<Self, BrokerError> {
        mint_secret("omag").map(Self)
    }

    #[must_use]
    pub fn from_raw(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn matches(&self, other: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), other.as_bytes())
    }
}

impl fmt::Debug for GrantToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GrantToken([REDACTED])")
    }
}

/// Scoped revocable bearer token issued for a narrow [`CallerIdentity::Loan`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LoanToken(String);

impl LoanToken {
    pub fn generate() -> Result<Self, BrokerError> {
        mint_secret("omal").map(Self)
    }

    #[must_use]
    pub fn from_raw(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn matches(&self, other: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), other.as_bytes())
    }
}

impl fmt::Debug for LoanToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LoanToken([REDACTED])")
    }
}

/// Optional window/profile restrictions chosen when pairing an owner controller.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerScope {
    /// If `Some`, the paired owner controller may only manage these windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_windows: Option<BTreeSet<WindowId>>,
    /// If `Some`, the paired owner controller may only manage these profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_profiles: Option<BTreeSet<ProfileId>>,
}

/// Explicit workspace/window scope for an `OrganizeGrant`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrganizeGrantScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<WindowId>,
}

/// Explicit narrow scope for an `ExternalClient` session (starts empty / look-only).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalClientScope {
    pub allowed_actions: BTreeSet<ActionId>,
    pub allowed_windows: BTreeSet<WindowId>,
    pub allowed_tabs: BTreeSet<TabId>,
}

/// Narrow read-only scope for a `Loan` (chosen text/region only; zero page control).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoanScope {
    pub tab_id: TabId,
    pub document_id: Option<DocumentId>,
    pub text_snapshot: String,
    pub expires_at_ms: Option<u64>,
}

/// Authenticated caller identity attached to a broker connection or direct dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallerIdentity {
    /// Paired human owner controller verified against a broker-issued [`PairingToken`].
    Owner { pairing_id: String, label: String },
    /// Isolated external client (e.g. T3 / Codex / Claude) starting with look-only access.
    ExternalClient {
        session_id: String,
        client_id: String,
    },
    /// Scoped, revocable metadata-only + atomic-undoable organization grant.
    OrganizeGrant { grant_id: String, label: String },
    /// Narrow shared text/region loan with zero page control, evaluation, or capture.
    Loan { loan_id: String },
}

impl CallerIdentity {
    /// Short non-secret summary suitable for responses and `capabilities`.
    #[must_use]
    pub fn summary(&self) -> CallerSummary {
        match self {
            Self::Owner { pairing_id, label } => CallerSummary {
                kind: "owner".to_owned(),
                id: pairing_id.clone(),
                label: Some(label.clone()),
            },
            Self::ExternalClient {
                session_id,
                client_id,
            } => CallerSummary {
                kind: "external_client".to_owned(),
                id: session_id.clone(),
                label: Some(client_id.clone()),
            },
            Self::OrganizeGrant { grant_id, label } => CallerSummary {
                kind: "organize_grant".to_owned(),
                id: grant_id.clone(),
                label: Some(label.clone()),
            },
            Self::Loan { loan_id } => CallerSummary {
                kind: "loan".to_owned(),
                id: loan_id.clone(),
                label: None,
            },
        }
    }

    #[must_use]
    pub const fn is_owner(&self) -> bool {
        matches!(self, Self::Owner { .. })
    }
}

/// Non-secret caller identity summary returned after authentication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerSummary {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Handshake payload sent by a client as its first message over the Unix socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientHandshake {
    /// Authenticate as paired Owner using an explicit broker-issued [`PairingToken`].
    Owner { token: PairingToken },
    /// Connect as an unprivileged ExternalClient (starts look-only; zero owner authority).
    External { client_id: String },
    /// Authenticate as a scoped, revocable OrganizeGrant using a broker-issued [`GrantToken`].
    OrganizeGrant { token: GrantToken },
    /// Authenticate as a narrow Loan reader using a broker-issued [`LoanToken`].
    Loan { token: LoanToken },
}

/// Current lifecycle status of a queued human decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Pending,
    Approved,
    Denied,
}

/// Human decision resolution supplied strictly by browser-owned chrome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionOutcome {
    Approve,
    Deny,
}

/// Pending human approval record queued when an action requires in-chrome consent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDecision {
    pub decision_id: String,
    pub caller: CallerSummary,
    pub action: ActionId,
    pub requested_action: Option<ActionId>,
    pub target: TargetRef,
    pub reason: String,
    pub created_at_ms: u64,
    pub status: DecisionStatus,
}
