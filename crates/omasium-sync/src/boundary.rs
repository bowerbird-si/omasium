//! Hard Tier-C and Tier-B Trust Boundary Firewall (`docs/sync.md` §2).
//!
//! Browser data is partitioned into three strict trust tiers:
//! - [`TrustTier::TierA`]: User-owned syncable state (bookmarks, pins, folders,
//!   workspaces without Hyprland display/slot mappings, Reading List, notes,
//!   non-private open-tab snapshots, opt-in cleaned history, Shield overrides,
//!   routing rules).
//! - [`TrustTier::TierB`]: Active site sign-ins, cookies, site storage, and
//!   password databases. **Strictly forbidden** from entering any ordinary sync
//!   op-log or continuous relay; confined solely to an explicit, user-confirmed,
//!   one-time encrypted [`crate::tailscale::ProfileTransferBundle`].
//! - [`TrustTier::TierC`]: Strictly device-local and ephemeral secrets/sessions
//!   (Private windows/tabs/downloads, broker/agent session tokens, active loans
//!   or grants, pairing secrets, `omasium-vault` credentials, local device paths
//!   and sockets, Hyprland display/slot mappings, active WebAuthn/passkey session
//!   artifacts, HTTP/GPU caches, local `config.lua`). **NEVER** permitted in
//!   op-logs, relays, exports, or profile transfers.

use crate::error::SyncError;
use crate::oplog::{DeviceTabSnapshot, SyncOp, SyncPayload};
use serde::{Deserialize, Serialize};
use url::Url;

/// Compile-time sealed trait module ensuring only vetted Tier-A payload types
/// can implement [`SyncableTierA`].
pub(crate) mod sealed {
    pub trait Sealed {}
}

/// Compile-time marker implemented exclusively for vetted [`TrustTier::TierA`]
/// sync payload types.
///
/// Tier-B (`Cookies`, `SiteStorage`, `PasswordDb`) and Tier-C (`Private*`,
/// `BrokerSessionToken`, `VaultCredential`, `WebAuthnPasskeySession`, etc.)
/// types intentionally do NOT implement this trait.
pub trait SyncableTierA: sealed::Sealed {
    /// Classify the exact Tier-A artifact kind represented by this payload.
    fn artifact_kind(&self) -> DataArtifactKind;
}

/// Three-tier trust classification from `docs/sync.md` §2.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTier {
    /// Ordinary user-owned syncable state (opt-in by category).
    TierA,
    /// Active site sign-ins, cookies, site storage, password DBs.
    /// Confined exclusively to explicit, user-confirmed one-time encrypted
    /// profile bootstrap transfers.
    TierB,
    /// Strictly device-local / ephemeral secrets and private browsing state.
    /// Hard-refused everywhere in `omasium-sync`.
    TierC,
}

/// Exhaustive classification of browser data artifacts checked by the firewall.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataArtifactKind {
    // --- Tier A: Syncable state ---
    Bookmark,
    Pin,
    Folder,
    GlobalPin,
    Workspace,
    ProfileDefinition,
    ReadingListItem,
    ReadingListAsset,
    Note,
    OpenTabSnapshot,
    CleanedHistory,
    ShieldOverride,
    RoutingRule,
    ExtensionList,
    NonSecretPreference,

    // --- Tier B: One-time user-confirmed encrypted transfer ONLY ---
    Cookies,
    SiteStorage,
    PasswordDb,
    ActiveSiteSignIn,

    // --- Tier C: Strictly device-local, NEVER synced or transferred ---
    PrivateWindow,
    PrivateTab,
    PrivateDownload,
    BrokerSessionToken,
    AgentGrantOrLoan,
    PairingSecret,
    VaultCredential,
    LocalDevicePathOrSocket,
    HyprlandDesktopMapping,
    WebAuthnPasskeySession,
    HttpOrGpuCache,
    LocalConfigLua,
}

impl DataArtifactKind {
    /// Return the static [`TrustTier`] for this artifact kind.
    #[must_use]
    pub const fn trust_tier(self) -> TrustTier {
        match self {
            Self::Bookmark
            | Self::Pin
            | Self::Folder
            | Self::GlobalPin
            | Self::Workspace
            | Self::ProfileDefinition
            | Self::ReadingListItem
            | Self::ReadingListAsset
            | Self::Note
            | Self::OpenTabSnapshot
            | Self::CleanedHistory
            | Self::ShieldOverride
            | Self::RoutingRule
            | Self::ExtensionList
            | Self::NonSecretPreference => TrustTier::TierA,

            Self::Cookies | Self::SiteStorage | Self::PasswordDb | Self::ActiveSiteSignIn => {
                TrustTier::TierB
            }

            Self::PrivateWindow
            | Self::PrivateTab
            | Self::PrivateDownload
            | Self::BrokerSessionToken
            | Self::AgentGrantOrLoan
            | Self::PairingSecret
            | Self::VaultCredential
            | Self::LocalDevicePathOrSocket
            | Self::HyprlandDesktopMapping
            | Self::WebAuthnPasskeySession
            | Self::HttpOrGpuCache
            | Self::LocalConfigLua => TrustTier::TierC,
        }
    }

    /// Stable snake_case name used in audit and boundary-violation error messages.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bookmark => "bookmark",
            Self::Pin => "pin",
            Self::Folder => "folder",
            Self::GlobalPin => "global_pin",
            Self::Workspace => "workspace",
            Self::ProfileDefinition => "profile_definition",
            Self::ReadingListItem => "reading_list_item",
            Self::ReadingListAsset => "reading_list_asset",
            Self::Note => "note",
            Self::OpenTabSnapshot => "open_tab_snapshot",
            Self::CleanedHistory => "cleaned_history",
            Self::ShieldOverride => "shield_override",
            Self::RoutingRule => "routing_rule",
            Self::ExtensionList => "extension_list",
            Self::NonSecretPreference => "non_secret_preference",
            Self::Cookies => "cookies",
            Self::SiteStorage => "site_storage",
            Self::PasswordDb => "password_db",
            Self::ActiveSiteSignIn => "active_site_sign_in",
            Self::PrivateWindow => "private_window",
            Self::PrivateTab => "private_tab",
            Self::PrivateDownload => "private_download",
            Self::BrokerSessionToken => "broker_session_token",
            Self::AgentGrantOrLoan => "agent_grant_or_loan",
            Self::PairingSecret => "pairing_secret",
            Self::VaultCredential => "vault_credential",
            Self::LocalDevicePathOrSocket => "local_device_path_or_socket",
            Self::HyprlandDesktopMapping => "hyprland_desktop_mapping",
            Self::WebAuthnPasskeySession => "webauthn_passkey_session",
            Self::HttpOrGpuCache => "http_or_gpu_cache",
            Self::LocalConfigLua => "local_config_lua",
        }
    }
}

/// Untyped browser candidate artifact submitted to the runtime firewall before
/// constructing a sync operation or transfer entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawSyncCandidate {
    pub kind: DataArtifactKind,
    pub is_private: bool,
    pub has_active_loans_or_grants: bool,
    pub contains_cookies_or_tokens: bool,
    pub url: Option<String>,
    pub local_path: Option<String>,
    pub raw_metadata_keys: Vec<String>,
}

impl RawSyncCandidate {
    /// Convenience constructor for an ordinary non-private candidate of `kind`.
    #[must_use]
    pub fn ordinary(kind: DataArtifactKind) -> Self {
        Self {
            kind,
            is_private: false,
            has_active_loans_or_grants: false,
            contains_cookies_or_tokens: false,
            url: None,
            local_path: None,
            raw_metadata_keys: Vec::new(),
        }
    }
}

/// Forbidden field/metadata keys that MUST NEVER appear in any Tier-A op-log
/// patch or record payload.
const FORBIDDEN_TIER_C_KEYS: &[&str] = &[
    "is_private",
    "private",
    "private_window",
    "private_tab",
    "private_download",
    "broker_token",
    "broker_session_token",
    "agent_token",
    "active_loans",
    "active_grants",
    "pairing_secret",
    "vault_credential",
    "vault_secret",
    "vault_token",
    "socket_path",
    "local_socket",
    "local_device_path",
    "desktop_mapping",
    "desktop_display",
    "desktop_slot",
    "hyprland_display",
    "hyprland_slot",
    "webauthn_session",
    "passkey_session",
    "passkey_assertion",
    "form_values",
    "config_lua",
];

/// Forbidden Tier-B keys that MUST NEVER appear in ordinary sync op-logs.
const FORBIDDEN_TIER_B_KEYS: &[&str] = &[
    "cookies",
    "cookie_jar",
    "raw_cookies",
    "site_storage",
    "local_storage",
    "session_storage",
    "indexeddb",
    "password_db",
    "login_data",
    "refresh_token",
    "session_cookie",
];

/// Structured secret/socket markers that indicate leaked Tier-C or Tier-B data.
const FORBIDDEN_TIER_C_VALUE_MARKERS: &[&str] = &[
    "omasium_broker_tok_",
    "omasium_agent_grant_",
    "omasium_pair_sec_",
    "omasium_vault_sec_",
    "omasium_webauthn_sess_",
    "omasium-vault://",
    "omasium-broker://",
    "tailscaled.sock",
    "omasium-broker.sock",
    "omasium.sock",
    "/var/run/tailscale/",
    "/run/user/",
];

const FORBIDDEN_TIER_B_VALUE_MARKERS: &[&str] = &["Set-Cookie:", "Cookie: "];

/// Runtime enforcement firewall governing every boundary in `omasium-sync`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrustBoundaryFirewall;

impl TrustBoundaryFirewall {
    /// Return the [`TrustTier`] for an artifact kind.
    #[must_use]
    pub const fn classify(kind: DataArtifactKind) -> TrustTier {
        kind.trust_tier()
    }

    /// Assert that `kind` is permitted inside the ordinary sync op-log.
    ///
    /// Allows ONLY [`TrustTier::TierA`]. Both [`TrustTier::TierB`] and
    /// [`TrustTier::TierC`] are hard-refused.
    pub fn assert_oplog_allowed(kind: DataArtifactKind) -> Result<(), SyncError> {
        match kind.trust_tier() {
            TrustTier::TierA => Ok(()),
            TrustTier::TierB => Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierB,
                kind: kind.as_str().to_owned(),
                reason: "Tier B sign-in/cookie/storage artifacts are strictly forbidden in sync op-logs; use explicit one-time ProfileTransferBundle".to_owned(),
            }),
            TrustTier::TierC => Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: kind.as_str().to_owned(),
                reason: "Tier C strictly device-local/private/secret artifacts may NEVER enter sync op-logs".to_owned(),
            }),
        }
    }

    /// Assert that `kind` is permitted inside a one-time encrypted
    /// [`crate::tailscale::ProfileTransferBundle`].
    ///
    /// - [`TrustTier::TierC`] is ALWAYS refused, even when `user_confirmed == true`.
    /// - [`TrustTier::TierB`] and [`TrustTier::TierA`] require `user_confirmed == true`.
    pub fn assert_profile_transfer_allowed(
        kind: DataArtifactKind,
        user_confirmed: bool,
    ) -> Result<(), SyncError> {
        if kind.trust_tier() == TrustTier::TierC {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: kind.as_str().to_owned(),
                reason: "Tier C artifacts (private windows, broker tokens, vault credentials, local sockets, WebAuthn sessions) are forbidden even in one-time profile transfers".to_owned(),
            });
        }
        if !user_confirmed {
            return Err(SyncError::TransferNotConfirmed);
        }
        Ok(())
    }

    /// Validate an untyped [`RawSyncCandidate`] before admitting it to the op-log.
    pub fn check_candidate_for_oplog(candidate: &RawSyncCandidate) -> Result<(), SyncError> {
        Self::assert_oplog_allowed(candidate.kind)?;
        if candidate.is_private {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: DataArtifactKind::PrivateTab.as_str().to_owned(),
                reason: "private window/tab/download state may never enter sync op-logs".to_owned(),
            });
        }
        if candidate.has_active_loans_or_grants {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: DataArtifactKind::AgentGrantOrLoan.as_str().to_owned(),
                reason: "active broker/agent loans and grants may never enter sync op-logs"
                    .to_owned(),
            });
        }
        if candidate.contains_cookies_or_tokens {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierB,
                kind: DataArtifactKind::Cookies.as_str().to_owned(),
                reason: "cookies and active session tokens may never enter sync op-logs".to_owned(),
            });
        }
        if let Some(ref url) = candidate.url {
            Self::validate_clean_url(url, "candidate.url")?;
        }
        if let Some(ref path) = candidate.local_path {
            Self::validate_relative_sync_path(path, "candidate.local_path")?;
        }
        for key in &candidate.raw_metadata_keys {
            Self::validate_field_name(key)?;
        }
        Ok(())
    }

    /// Validate an untyped [`RawSyncCandidate`] for a one-time profile transfer.
    pub fn check_candidate_for_profile_transfer(
        candidate: &RawSyncCandidate,
        user_confirmed: bool,
    ) -> Result<(), SyncError> {
        Self::assert_profile_transfer_allowed(candidate.kind, user_confirmed)?;
        if candidate.is_private {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: DataArtifactKind::PrivateWindow.as_str().to_owned(),
                reason: "private browsing state is strictly excluded from profile transfers"
                    .to_owned(),
            });
        }
        if candidate.has_active_loans_or_grants {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: DataArtifactKind::AgentGrantOrLoan.as_str().to_owned(),
                reason: "active broker/agent grants and loans are strictly excluded from profile transfers".to_owned(),
            });
        }
        if let Some(ref path) = candidate.local_path {
            Self::validate_no_tier_c_markers(path, "candidate.local_path")?;
        }
        Ok(())
    }

    /// Validate a field name used in a per-field LWW patch (`SyncPayload::PatchEntityFields`).
    pub fn validate_field_name(field_name: &str) -> Result<(), SyncError> {
        let lower = field_name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return Err(SyncError::InvalidOp("empty patch field name".to_owned()));
        }
        if FORBIDDEN_TIER_C_KEYS.contains(&lower.as_str()) {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: lower,
                reason: "forbidden Tier C metadata field rejected from sync op-log".to_owned(),
            });
        }
        if FORBIDDEN_TIER_B_KEYS.contains(&lower.as_str()) {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierB,
                kind: lower,
                reason: "forbidden Tier B cookie/storage/password field rejected from sync op-log"
                    .to_owned(),
            });
        }
        Ok(())
    }

    /// Reject forbidden Tier-C secret/socket markers and raw Tier-B cookie dumps.
    pub fn validate_no_forbidden_markers(text: &str, field_name: &str) -> Result<(), SyncError> {
        Self::validate_no_tier_c_markers(text, field_name)?;
        for marker in FORBIDDEN_TIER_B_VALUE_MARKERS {
            if text.contains(marker) {
                return Err(SyncError::BoundaryViolation {
                    tier: TrustTier::TierB,
                    kind: DataArtifactKind::Cookies.as_str().to_owned(),
                    reason: format!(
                        "field '{field_name}' contains raw cookie header marker '{marker}'"
                    ),
                });
            }
        }
        Ok(())
    }

    /// Reject strictly Tier-C secret/socket/token markers in any string value.
    pub fn validate_no_tier_c_markers(text: &str, field_name: &str) -> Result<(), SyncError> {
        for marker in FORBIDDEN_TIER_C_VALUE_MARKERS {
            if text.contains(marker) {
                return Err(SyncError::BoundaryViolation {
                    tier: TrustTier::TierC,
                    kind: DataArtifactKind::LocalDevicePathOrSocket
                        .as_str()
                        .to_owned(),
                    reason: format!(
                        "field '{field_name}' contains forbidden Tier C marker '{marker}'"
                    ),
                });
            }
        }
        Ok(())
    }

    /// Validate that a synced/sent URL is a clean web or browser URL with no
    /// local device filesystem/socket scheme, no `javascript:`, and no embedded
    /// credentials (`user:password@host`).
    pub fn validate_clean_url(raw_url: &str, field_name: &str) -> Result<(), SyncError> {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            return Err(SyncError::InvalidOp(format!(
                "field '{field_name}' URL cannot be empty"
            )));
        }
        Self::validate_no_forbidden_markers(trimmed, field_name)?;
        let parsed = Url::parse(trimmed).map_err(|err| {
            SyncError::InvalidOp(format!(
                "field '{field_name}' invalid URL '{trimmed}': {err}"
            ))
        })?;
        match parsed.scheme() {
            "http" | "https" => {}
            "file" | "unix" => {
                return Err(SyncError::BoundaryViolation {
                    tier: TrustTier::TierC,
                    kind: DataArtifactKind::LocalDevicePathOrSocket
                        .as_str()
                        .to_owned(),
                    reason: format!(
                        "field '{field_name}' uses local device scheme '{}://'",
                        parsed.scheme()
                    ),
                });
            }
            "omasium-vault" | "omasium-broker" => {
                return Err(SyncError::BoundaryViolation {
                    tier: TrustTier::TierC,
                    kind: DataArtifactKind::VaultCredential.as_str().to_owned(),
                    reason: format!(
                        "field '{field_name}' references local secret scheme '{}://'",
                        parsed.scheme()
                    ),
                });
            }
            "javascript" | "data" => {
                return Err(SyncError::BoundaryViolation {
                    tier: TrustTier::TierC,
                    kind: DataArtifactKind::LocalDevicePathOrSocket
                        .as_str()
                        .to_owned(),
                    reason: format!(
                        "field '{field_name}' uses unsafe non-syncable scheme '{}:'",
                        parsed.scheme()
                    ),
                });
            }
            other => {
                return Err(SyncError::InvalidOp(format!(
                    "field '{field_name}' unsupported URL scheme '{other}'"
                )));
            }
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: DataArtifactKind::VaultCredential.as_str().to_owned(),
                reason: format!("field '{field_name}' URL must not embed credentials/userinfo"),
            });
        }
        Ok(())
    }

    /// Validate that a synced relative path (such as a Reading List or Note
    /// `.md` relative filename) never escapes to an absolute local filesystem or
    /// Unix socket path.
    pub fn validate_relative_sync_path(path: &str, field_name: &str) -> Result<(), SyncError> {
        if path.is_empty() {
            return Ok(());
        }
        Self::validate_no_tier_c_markers(path, field_name)?;
        if path.starts_with('/')
            || path.starts_with('\\')
            || path.contains("..")
            || path.contains('\0')
        {
            return Err(SyncError::BoundaryViolation {
                tier: TrustTier::TierC,
                kind: DataArtifactKind::LocalDevicePathOrSocket
                    .as_str()
                    .to_owned(),
                reason: format!("field '{field_name}' must be a clean relative path, got '{path}'"),
            });
        }
        Ok(())
    }

    /// Deep-inspect an entire [`SyncOp`] before appending locally or applying
    /// remotely.
    pub fn validate_sync_op(op: &SyncOp) -> Result<(), SyncError> {
        if op.seq == 0 {
            return Err(SyncError::InvalidOp("op seq must be >= 1".to_owned()));
        }
        if op.entity_id.trim().is_empty() {
            return Err(SyncError::InvalidOp(
                "op entity_id cannot be empty".to_owned(),
            ));
        }
        Self::assert_oplog_allowed(op.payload.artifact_kind())?;

        match &op.payload {
            SyncPayload::UpsertBookmark(bm) => {
                Self::validate_clean_url(&bm.url, "bookmark.url")?;
                Self::validate_clean_url(&bm.canonical_url, "bookmark.canonical_url")?;
                Self::validate_no_forbidden_markers(&bm.title, "bookmark.title")?;
                Self::validate_no_forbidden_markers(&bm.path_tags, "bookmark.path_tags")?;
            }
            SyncPayload::UpsertPin(pin) => {
                Self::validate_clean_url(&pin.home_url, "pin.home_url")?;
                Self::validate_clean_url(&pin.current_url, "pin.current_url")?;
                Self::validate_no_forbidden_markers(&pin.title, "pin.title")?;
            }
            SyncPayload::UpsertFolder(folder) => {
                Self::validate_no_forbidden_markers(&folder.title, "folder.title")?;
            }
            SyncPayload::UpsertWorkspace(ws) => {
                Self::validate_no_forbidden_markers(&ws.name, "workspace.name")?;
                if let Some(ref link) = ws.project_link {
                    if let Some(ref repo) = link.git_repo {
                        Self::validate_no_tier_c_markers(repo, "workspace.project_link.git_repo")?;
                    }
                    if let Some(ref t3) = link.t3_project {
                        Self::validate_no_tier_c_markers(t3, "workspace.project_link.t3_project")?;
                    }
                    if let Some(ref dev) = link.dev_machine {
                        Self::validate_no_tier_c_markers(
                            dev,
                            "workspace.project_link.dev_machine",
                        )?;
                    }
                }
            }
            SyncPayload::UpsertProfile(profile) => {
                Self::validate_no_forbidden_markers(&profile.name, "profile.name")?;
            }
            SyncPayload::UpsertReadingItem(item) => {
                Self::validate_clean_url(&item.url, "reading_item.url")?;
                Self::validate_clean_url(&item.canonical_url, "reading_item.canonical_url")?;
                Self::validate_no_forbidden_markers(&item.title, "reading_item.title")?;
                Self::validate_relative_sync_path(&item.relative_path, "reading_item.path")?;
                if let Some(ref body) = item.body_markdown {
                    Self::validate_no_forbidden_markers(body, "reading_item.body_markdown")?;
                }
            }
            SyncPayload::UpsertNote(note) => {
                if let Some(ref url) = note.canonical_url {
                    Self::validate_clean_url(url, "note.canonical_url")?;
                }
                Self::validate_no_forbidden_markers(&note.title, "note.title")?;
                Self::validate_relative_sync_path(&note.relative_path, "note.path")?;
                Self::validate_no_forbidden_markers(&note.body_markdown, "note.body_markdown")?;
            }
            SyncPayload::ReplaceOpenTabs(snapshot) => {
                Self::validate_open_tab_snapshot(snapshot)?;
            }
            SyncPayload::UpsertHistory(visit) => {
                if visit.is_private {
                    return Err(SyncError::BoundaryViolation {
                        tier: TrustTier::TierC,
                        kind: DataArtifactKind::PrivateTab.as_str().to_owned(),
                        reason: "private history visits may never enter sync op-logs".to_owned(),
                    });
                }
                Self::validate_clean_url(&visit.url, "history.url")?;
                Self::validate_no_forbidden_markers(&visit.title, "history.title")?;
                Self::validate_no_forbidden_markers(&visit.excerpt, "history.excerpt")?;
            }
            SyncPayload::UpsertShieldOverride(ov) => {
                Self::validate_no_forbidden_markers(&ov.host, "shield_override.host")?;
                for allowed in &ov.allowed_hosts {
                    Self::validate_no_forbidden_markers(allowed, "shield_override.allowed_hosts")?;
                }
            }
            SyncPayload::UpsertRoutingRule(rule) => {
                Self::validate_no_forbidden_markers(&rule.pattern, "routing_rule.pattern")?;
                if let Some(ref ws) = rule.target_workspace {
                    Self::validate_no_forbidden_markers(ws, "routing_rule.target_workspace")?;
                }
                if let Some(ref prof) = rule.target_profile {
                    Self::validate_no_forbidden_markers(prof, "routing_rule.target_profile")?;
                }
            }
            SyncPayload::PatchEntityFields { fields } => {
                if fields.is_empty() {
                    return Err(SyncError::InvalidOp(
                        "patch op must contain at least one field".to_owned(),
                    ));
                }
                for (key, value) in fields {
                    Self::validate_field_name(key)?;
                    if let Some(s) = value.as_str() {
                        if key == "url"
                            || key == "canonical_url"
                            || key == "home_url"
                            || key == "current_url"
                        {
                            Self::validate_clean_url(s, key)?;
                        } else if key == "relative_path" || key == "file_path" {
                            Self::validate_relative_sync_path(s, key)?;
                        } else {
                            Self::validate_no_forbidden_markers(s, key)?;
                        }
                    } else {
                        let serialized = serde_json::to_string(value)?;
                        Self::validate_no_forbidden_markers(&serialized, key)?;
                    }
                }
            }
            SyncPayload::Tombstone { reason } => {
                if let Some(r) = reason {
                    Self::validate_no_forbidden_markers(r, "tombstone.reason")?;
                }
            }
        }
        Ok(())
    }

    /// Validate a per-device open-tab snapshot: zero private tabs, zero active
    /// loans/grants, and clean URLs only.
    pub fn validate_open_tab_snapshot(snapshot: &DeviceTabSnapshot) -> Result<(), SyncError> {
        for tab in &snapshot.tabs {
            if tab.is_private {
                return Err(SyncError::BoundaryViolation {
                    tier: TrustTier::TierC,
                    kind: DataArtifactKind::PrivateTab.as_str().to_owned(),
                    reason: format!(
                        "private tab '{}' is strictly forbidden in open-tab sync snapshots",
                        tab.tab_id
                    ),
                });
            }
            if tab.has_active_loans_or_grants {
                return Err(SyncError::BoundaryViolation {
                    tier: TrustTier::TierC,
                    kind: DataArtifactKind::AgentGrantOrLoan.as_str().to_owned(),
                    reason: format!(
                        "tab '{}' with active broker loans/grants is forbidden in sync snapshots",
                        tab.tab_id
                    ),
                });
            }
            Self::validate_clean_url(&tab.url, "open_tab.url")?;
            Self::validate_no_forbidden_markers(&tab.title, "open_tab.title")?;
        }
        Ok(())
    }
}
