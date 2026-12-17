//! Versioned protocol wire types, stable CLI exit codes, authority metadata,
//! and JSON Lines event envelopes (`docs/cli.md`).

use omasium_engine::EngineCapabilities;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;
use thiserror::Error;

/// Current wire and catalog protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Stable CLI exit status for [`ActionStatus::Ok`].
pub const EXIT_OK: i32 = 0;

/// Stable CLI exit status for malformed local CLI arguments or request framing.
pub const EXIT_INVALID_REQUEST: i32 = 2;

/// Stable CLI exit status for [`ActionStatus::PendingDecision`].
pub const EXIT_PENDING_DECISION: i32 = 10;

/// Stable CLI exit status for [`ActionStatus::Denied`].
pub const EXIT_DENIED: i32 = 11;

/// Stable CLI exit status for [`ActionStatus::Unsupported`].
pub const EXIT_UNSUPPORTED: i32 = 12;

/// Stable CLI exit status for [`ActionStatus::StaleTarget`].
pub const EXIT_STALE_TARGET: i32 = 13;

/// Stable CLI exit status for [`ActionStatus::Timeout`].
pub const EXIT_TIMEOUT: i32 = 14;

/// Stable CLI exit status for [`ActionStatus::Disconnected`].
pub const EXIT_DISCONNECTED: i32 = 15;

/// Errors returned when validating an [`ActionId`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ActionIdError {
    #[error("action ID cannot be empty")]
    Empty,
    #[error("invalid action ID '{0}': segments must use lowercase ASCII letters, digits, or '_'")]
    InvalidFormat(String),
}

/// Stable action identifier shared by UI shortcuts, command palette, CLI, and Lua
/// (e.g. `tab.open`, `organization.stash`, `commands`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ActionId(String);

impl ActionId {
    /// Validate and construct a new [`ActionId`].
    pub fn try_new(raw: impl Into<String>) -> Result<Self, ActionIdError> {
        let s = raw.into();
        if s.is_empty() {
            return Err(ActionIdError::Empty);
        }
        let valid = s.split('.').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
                && seg.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        });
        if !valid {
            return Err(ActionIdError::InvalidFormat(s));
        }
        Ok(Self(s))
    }

    /// Construct a validated [`ActionId`], panicking if malformed (for static catalog entries).
    #[must_use]
    pub fn new(raw: &str) -> Self {
        Self::try_new(raw).unwrap_or_else(|err| panic!("invalid static ActionId '{raw}': {err}"))
    }

    /// Return the canonical string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return the leading domain segment (`"tab"` for `"tab.open"`), if dotted.
    #[must_use]
    pub fn domain_prefix(&self) -> &str {
        self.0.split('.').next().unwrap_or(&self.0)
    }
}

impl AsRef<str> for ActionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ActionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ActionId {
    type Err = ActionIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_new(s)
    }
}

impl Serialize for ActionId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ActionId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::try_new(s).map_err(de::Error::custom)
    }
}

/// Functional subsystem grouping for catalog discovery and filtering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionDomain {
    Discovery,
    Window,
    Tab,
    Split,
    Organization,
    Panel,
    Reader,
    Bookmark,
    Note,
    Shield,
    Routing,
    Downloads,
    Media,
    Pip,
    Memory,
    Extension,
    Auth,
    Sync,
    Supervision,
}

/// Who is authorized to invoke an action (`docs/cli.md` "Who can do what").
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityRequirement {
    /// Public catalog/capabilities introspection (always scoped to caller visibility).
    PublicDiscovery,
    /// Strictly paired human owner (UI or paired Owner CLI). External clients,
    /// `OrganizeGrant`, and `Loan` callers are strictly denied.
    OwnerOnly,
    /// Owner UI/CLI, or an explicit, scoped, revocable `OrganizeGrant` operating
    /// on non-private metadata and undoable organization transactions.
    OwnerOrOrganizeGrant,
    /// Owner UI/CLI, or an `ExternalClient` holding an explicit, active grant for
    /// this action and target.
    OwnerOrApprovedGrant,
    /// Owner UI/CLI, `ExternalClient` on its own isolated session, or `Loan` on
    /// its loaned region (never grants page control or capture).
    SessionRead,
    /// Requires an explicit human decision inside trusted browser chrome.
    /// External callers can never self-approve.
    HumanDecisionOnly,
}

/// Confirmation rule associated with an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationRule {
    /// No interactive confirmation required once authority passes.
    None,
    /// External callers without an active grant may trigger a `PendingDecision`
    /// prompt when explicitly requesting approval.
    ExternalApproval,
    /// Always requires an explicit in-chrome human confirmation (`PendingDecision`).
    AlwaysHumanConfirmation,
    /// Strictly interactive human-only workflow (never automated without human step).
    HumanDecisionOnly,
}

/// How an action interacts with Private windows (`docs/cli.md`, `docs/right-panel.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivateWindowPolicy {
    /// Allowed for Owner on Private windows; strictly denied to all non-Owner callers.
    OwnerOnly,
    /// Requires explicit human confirmation before persisting anything from a Private window.
    ConfirmOnPrivateWrite,
    /// Never permitted on Private windows (e.g. Quick Stash, session persistence, external access).
    NeverPrivate,
}

/// Target entity category accepted by an action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    None,
    Browser,
    Window,
    Tab,
    Pane,
    Workspace,
    Profile,
    Pin,
    GlobalPin,
    Folder,
    SplitPair,
    Batch,
    Host,
    Bookmark,
    ReadingItem,
    Note,
    Download,
    Extension,
    RouteRule,
    Session,
    Grant,
}

/// Concrete target identifiers carried on an [`ActionRequest`] and echoed in
/// [`ActionResponse`] and [`EventEnvelope`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_pair_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Interactive convenience flag (`--focused`). Strictly denied for
    /// background external clients (`docs/cli.md`: a background client never
    /// inherits the user's current focus).
    #[serde(default)]
    pub use_focused: bool,
}

impl TargetRef {
    #[must_use]
    pub fn window(window_id: impl Into<String>) -> Self {
        Self {
            window_id: Some(window_id.into()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn tab(tab_id: impl Into<String>) -> Self {
        Self {
            tab_id: Some(tab_id.into()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn workspace(workspace_id: impl Into<String>) -> Self {
        Self {
            workspace_id: Some(workspace_id.into()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn batch(batch_id: impl Into<String>) -> Self {
        Self {
            batch_id: Some(batch_id.into()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn host(host: impl Into<String>) -> Self {
        Self {
            host: Some(host.into()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn focused() -> Self {
        Self {
            use_focused: true,
            ..Self::default()
        }
    }
}

/// Typed parameter kind for CLI/Lua discovery (`omasium describe`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    String,
    Integer,
    Float,
    Boolean,
    StringList,
    Object,
    Array,
}

/// Typed parameter schema entry inside [`ActionSpec`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParamSpec {
    pub name: String,
    pub param_type: ParamType,
    pub required: bool,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
}

/// Availability tier of an action in the current release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionAvailability {
    /// Wired and executable in the current release.
    Shipped,
    /// Requires an engine or desktop capability gate.
    Gated,
    /// Reserved in the unified catalog for an upcoming phase.
    Planned,
}

/// Canonical action metadata registered once in [`crate::ActionCatalog`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionSpec {
    pub id: ActionId,
    pub domain: ActionDomain,
    pub summary: String,
    pub description: String,
    pub targets: Vec<TargetKind>,
    pub authority: AuthorityRequirement,
    pub confirmation: ConfirmationRule,
    pub private_window_policy: PrivateWindowPolicy,
    /// Whether an authorized owner (UI or paired Owner CLI) can invoke this directly.
    pub owner_callable: bool,
    /// Whether this action represents a documented human-decision-only step.
    pub human_decision_only: bool,
    /// Hard prohibition: external clients and `OrganizeGrant` ALWAYS receive `Denied`
    /// (never `PendingDecision`). True for `note.*`, `ext.*`, `setup.vault`, `auth.*`, etc.
    pub forbids_external_clients: bool,
    /// Whether a scoped `OrganizeGrant` may invoke this action within its granted scope.
    pub allows_organize_grant: bool,
    /// Whether a narrow `Loan` identity may invoke this action.
    pub allows_loan: bool,
    pub cancellable: bool,
    pub availability: ActionAvailability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_shortcut: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_capability: Option<String>,
    pub params: Vec<ParamSpec>,
    pub result_schema: Value,
    pub emitted_events: Vec<String>,
    pub examples: Vec<String>,
}

/// How the caller wants unauthorized grant-eligible actions handled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// Fail immediately with [`ActionStatus::Denied`] if authority is missing.
    #[default]
    EnforceOnly,
    /// If the action permits human approval for this caller class, queue a
    /// pending decision and return [`ActionStatus::PendingDecision`] with a
    /// `decision_id`. Hard-forbidden actions still return [`ActionStatus::Denied`].
    RequestApproval,
}

/// Versioned request sent from a CLI, Lua script, or external client to the broker.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    pub protocol_version: u32,
    pub request_id: String,
    pub action: ActionId,
    #[serde(default)]
    pub target: TargetRef,
    #[serde(default = "default_args_object")]
    pub args: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub approval_mode: ApprovalMode,
}

fn default_args_object() -> Value {
    Value::Object(serde_json::Map::new())
}

impl ActionRequest {
    /// Construct a v1 [`ActionRequest`] with empty JSON object arguments.
    #[must_use]
    pub fn new(request_id: impl Into<String>, action: ActionId) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: request_id.into(),
            action,
            target: TargetRef::default(),
            args: default_args_object(),
            timeout_ms: None,
            dry_run: false,
            approval_mode: ApprovalMode::EnforceOnly,
        }
    }

    #[must_use]
    pub fn with_target(mut self, target: TargetRef) -> Self {
        self.target = target;
        self
    }

    #[must_use]
    pub fn with_args(mut self, args: Value) -> Self {
        self.args = args;
        self
    }

    #[must_use]
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    #[must_use]
    pub fn with_approval_mode(mut self, mode: ApprovalMode) -> Self {
        self.approval_mode = mode;
        self
    }

    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }
}

/// Stable outcome status returned on every [`ActionResponse`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    Ok,
    PendingDecision,
    Denied,
    Unsupported,
    StaleTarget,
    Timeout,
    Disconnected,
}

impl ActionStatus {
    /// Map this protocol status to its stable CLI process exit code (`docs/cli.md`).
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Ok => EXIT_OK,
            Self::PendingDecision => EXIT_PENDING_DECISION,
            Self::Denied => EXIT_DENIED,
            Self::Unsupported => EXIT_UNSUPPORTED,
            Self::StaleTarget => EXIT_STALE_TARGET,
            Self::Timeout => EXIT_TIMEOUT,
            Self::Disconnected => EXIT_DISCONNECTED,
        }
    }

    /// Recover an [`ActionStatus`] from a stable CLI exit code.
    #[must_use]
    pub const fn from_exit_code(code: i32) -> Option<Self> {
        match code {
            EXIT_OK => Some(Self::Ok),
            EXIT_PENDING_DECISION => Some(Self::PendingDecision),
            EXIT_DENIED => Some(Self::Denied),
            EXIT_UNSUPPORTED => Some(Self::Unsupported),
            EXIT_STALE_TARGET => Some(Self::StaleTarget),
            EXIT_TIMEOUT => Some(Self::Timeout),
            EXIT_DISCONNECTED => Some(Self::Disconnected),
            _ => None,
        }
    }

    /// Whether the action completed successfully.
    #[must_use]
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// Structured error payload carried on non-`Ok` [`ActionResponse`] values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ActionError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

/// Versioned JSON Lines event envelope (`omasium events --jsonl`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub protocol_version: u32,
    pub event_id: String,
    pub sequence: u64,
    pub timestamp_ms: u64,
    pub event_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default)]
    pub target: TargetRef,
    #[serde(default = "default_args_object")]
    pub payload: Value,
}

impl EventEnvelope {
    /// Serialize this event as a single-line JSON Lines record (without trailing newline).
    pub fn to_jsonl(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// Versioned response returned by the broker for an [`ActionRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionResponse {
    pub protocol_version: u32,
    pub request_id: String,
    pub action: ActionId,
    #[serde(default)]
    pub target: TargetRef,
    pub status: ActionStatus,
    pub exit_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ActionError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<EventEnvelope>,
}

impl ActionResponse {
    /// Build a successful (`ActionStatus::Ok`) response.
    #[must_use]
    pub fn ok(req: &ActionRequest, result: Value) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: req.request_id.clone(),
            action: req.action.clone(),
            target: req.target.clone(),
            status: ActionStatus::Ok,
            exit_code: ActionStatus::Ok.exit_code(),
            result: Some(result),
            error: None,
            decision_id: None,
            events: Vec::new(),
        }
    }

    /// Build a `PendingDecision` response carrying an explicit `decision_id`.
    #[must_use]
    pub fn pending_decision(
        req: &ActionRequest,
        decision_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        let decision_id = decision_id.into();
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: req.request_id.clone(),
            action: req.action.clone(),
            target: req.target.clone(),
            status: ActionStatus::PendingDecision,
            exit_code: ActionStatus::PendingDecision.exit_code(),
            result: None,
            error: Some(ActionError::new("pending_decision", reason)),
            decision_id: Some(decision_id),
            events: Vec::new(),
        }
    }

    /// Build an error response for any non-`Ok` [`ActionStatus`].
    #[must_use]
    pub fn err(
        req: &ActionRequest,
        status: ActionStatus,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: req.request_id.clone(),
            action: req.action.clone(),
            target: req.target.clone(),
            status,
            exit_code: status.exit_code(),
            result: None,
            error: Some(ActionError::new(code, message)),
            decision_id: None,
            events: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_events(mut self, events: Vec<EventEnvelope>) -> Self {
        self.events = events;
        self
    }
}

/// Caller permission summary reported separately from engine capabilities (`docs/cli.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCapabilities {
    pub caller_kind: String,
    pub can_access_private_windows: bool,
    pub can_mutate_organization: bool,
    pub can_mutate_tabs: bool,
    pub can_access_owner_only: bool,
    pub private_step_suspended: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub granted_actions: Vec<String>,
}

/// Response payload for `capabilities`, keeping engine support strictly separate
/// from the current session's permissions (`docs/cli.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesReport {
    pub protocol_version: u32,
    pub engine: EngineCapabilities,
    pub session: SessionCapabilities,
}
