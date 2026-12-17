//! Authority boundaries, explicit dev-eval grants, and `omasium-broker`
//! dispatch wiring (`docs/cli.md` "Who can do what").

use crate::error::AutomationError;
use omasium_broker::{BrokerHost, CallerIdentity};
use omasium_engine::Engine;
use omasium_protocol::{ActionRequest, ActionResponse, ActionStatus};
use serde::{Deserialize, Serialize};

/// Explicit, narrow development evaluation grant bound to a single dedicated,
/// disposable development profile.
///
/// Ordinary `Main` profiles, `Private` windows, and `Look`/`Act`/`Organize`
/// grants NEVER unlock `page:eval` (`docs/cli.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevEvalGrant {
    pub grant_id: String,
    pub profile_id: String,
    pub profile_name: String,
}

impl DevEvalGrant {
    /// Construct a validated [`DevEvalGrant`], rejecting `Main`, `Private`, or empty names.
    pub fn try_new(
        grant_id: impl Into<String>,
        profile_id: impl Into<String>,
        profile_name: impl Into<String>,
    ) -> Result<Self, AutomationError> {
        let grant_id = grant_id.into();
        let profile_id = profile_id.into();
        let profile_name = profile_name.into();
        let trimmed = profile_name.trim();
        if trimmed.is_empty() {
            return Err(AutomationError::DevEvalDenied(
                "disposable dev profile name cannot be empty".to_owned(),
            ));
        }
        if trimmed.eq_ignore_ascii_case("main") {
            return Err(AutomationError::DevEvalDenied(
                "page:eval can never be granted on the Main human profile".to_owned(),
            ));
        }
        if trimmed.eq_ignore_ascii_case("private") {
            return Err(AutomationError::DevEvalDenied(
                "page:eval can never be granted on Private windows".to_owned(),
            ));
        }
        Ok(Self {
            grant_id,
            profile_id,
            profile_name: trimmed.to_owned(),
        })
    }
}

/// Effective authority attached to an automation or Lua workflow session.
#[derive(Clone, Debug)]
pub struct SessionAuthority {
    pub caller: CallerIdentity,
    /// Permitted to inspect visible page content (`snapshot`, `read_markdown`, `url`, `title`).
    pub allow_look: bool,
    /// Permitted to send input, navigate, intercept network routes, or open tabs.
    pub allow_act: bool,
    /// Permitted to invoke organization metadata/reorganization actions via `omasium-broker`.
    pub allow_organize: bool,
    /// Permitted to capture screenshots.
    pub allow_capture: bool,
    /// Explicit, separately-authorized disposable dev-profile `page:eval` grant.
    /// Always `None` unless explicitly authorized; never implied by `Owner`, `Look`, `Act`, or `Organize`.
    pub dev_eval: Option<DevEvalGrant>,
    /// Whether `omasium.tab("current")` / focused tab convenience is permitted.
    /// Background external clients never inherit user focus (`docs/cli.md`).
    pub allow_current_tab_alias: bool,
    /// Hard-block all Private windows even if caller would otherwise have owner privileges
    /// (e.g. automated Lua workflows running in external/untrusted contexts).
    pub forbid_private_windows: bool,
}

impl SessionAuthority {
    /// Paired owner automation session (`Look + Act + Organize + Capture`, NO `DevEval`).
    #[must_use]
    pub fn owner(caller: CallerIdentity) -> Self {
        Self {
            caller,
            allow_look: true,
            allow_act: true,
            allow_organize: true,
            allow_capture: true,
            dev_eval: None,
            allow_current_tab_alias: true,
            forbid_private_windows: false,
        }
    }

    /// Default external client session: Look-only, no act, no capture, no Private windows, no `DevEval`.
    #[must_use]
    pub fn look_only(caller: CallerIdentity) -> Self {
        Self {
            caller,
            allow_look: true,
            allow_act: false,
            allow_organize: false,
            allow_capture: false,
            dev_eval: None,
            allow_current_tab_alias: false,
            forbid_private_windows: true,
        }
    }

    /// Approved external workflow session with explicit `Look` + `Act` + `Capture` (still NO `DevEval`,
    /// NO `note.*`/`vault.*`, NO Private windows).
    #[must_use]
    pub fn approved_external_act(caller: CallerIdentity) -> Self {
        Self {
            caller,
            allow_look: true,
            allow_act: true,
            allow_organize: false,
            allow_capture: true,
            dev_eval: None,
            allow_current_tab_alias: false,
            forbid_private_windows: true,
        }
    }

    /// Scoped `OrganizeGrant` session: metadata/organization via broker ONLY — zero DOM look,
    /// zero page input, zero `DevEval`, zero Private windows.
    #[must_use]
    pub fn organize_only(caller: CallerIdentity) -> Self {
        Self {
            caller,
            allow_look: false,
            allow_act: false,
            allow_organize: true,
            allow_capture: false,
            dev_eval: None,
            allow_current_tab_alias: false,
            forbid_private_windows: true,
        }
    }

    /// Attach an explicit disposable dev-profile [`DevEvalGrant`].
    #[must_use]
    pub fn with_dev_eval(mut self, grant: DevEvalGrant) -> Self {
        self.dev_eval = Some(grant);
        self
    }

    /// Allow `"current"` alias when a script was explicitly bound to a `--tab` target.
    #[must_use]
    pub fn with_bound_current_tab(mut self, allow: bool) -> Self {
        self.allow_current_tab_alias = allow;
        self
    }

    /// Enforce Private-window exclusion regardless of caller kind.
    #[must_use]
    pub fn with_forbid_private_windows(mut self, forbid: bool) -> Self {
        self.forbid_private_windows = forbid;
        self
    }

    /// Revoke `DevEval` immediately (called on session revocation).
    pub fn revoke_dev_eval(&mut self) {
        self.dev_eval = None;
    }

    /// Verify this session may access a tab with the given privacy flag.
    pub fn check_tab_access(&self, is_private: bool) -> Result<(), AutomationError> {
        if is_private && (self.forbid_private_windows || !self.caller.is_owner()) {
            return Err(AutomationError::PrivateWindowForbidden);
        }
        Ok(())
    }

    /// Verify `Look` permission on a tab.
    pub fn check_look(&self, is_private: bool) -> Result<(), AutomationError> {
        self.check_tab_access(is_private)?;
        if !self.allow_look {
            return Err(AutomationError::PermissionDenied {
                code: "look_denied".to_owned(),
                message: format!(
                    "caller '{}' does not hold a Look grant for page inspection",
                    self.caller.summary().kind
                ),
            });
        }
        Ok(())
    }

    /// Verify `Act` permission on a tab.
    pub fn check_act(&self, is_private: bool) -> Result<(), AutomationError> {
        self.check_tab_access(is_private)?;
        if !self.allow_act {
            return Err(AutomationError::PermissionDenied {
                code: "act_denied".to_owned(),
                message: format!(
                    "caller '{}' does not hold an Act grant for page interaction",
                    self.caller.summary().kind
                ),
            });
        }
        Ok(())
    }

    /// Verify screenshot capture permission on a tab.
    pub fn check_capture(&self, is_private: bool) -> Result<(), AutomationError> {
        self.check_tab_access(is_private)?;
        if !self.allow_capture {
            return Err(AutomationError::PermissionDenied {
                code: "capture_denied".to_owned(),
                message: format!(
                    "caller '{}' does not hold a Capture grant",
                    self.caller.summary().kind
                ),
            });
        }
        Ok(())
    }

    /// Strictly enforce `page:eval(js)` authorization (`docs/cli.md`).
    ///
    /// Denied unless ALL hold:
    /// 1. Target tab is NOT Private.
    /// 2. Target tab runs in a dedicated disposable dev profile (NEVER `Main`).
    /// 3. Session holds an explicit [`DevEvalGrant`] matching the target dev profile.
    pub fn check_dev_eval(
        &self,
        profile_name: &str,
        is_private: bool,
        is_disposable_dev_profile: bool,
    ) -> Result<(), AutomationError> {
        if is_private {
            return Err(AutomationError::DevEvalDenied(
                "page:eval is strictly forbidden in Private windows".to_owned(),
            ));
        }
        if profile_name.eq_ignore_ascii_case("main") {
            return Err(AutomationError::DevEvalDenied(
                "page:eval is strictly forbidden on the signed-in Main profile".to_owned(),
            ));
        }
        if !is_disposable_dev_profile {
            return Err(AutomationError::DevEvalDenied(format!(
                "profile '{profile_name}' is not a dedicated disposable dev profile"
            )));
        }
        let Some(grant) = &self.dev_eval else {
            return Err(AutomationError::DevEvalDenied(
                "explicit DevEval grant required (Look, Act, Organize, and ordinary Main sessions never unlock page:eval)".to_owned(),
            ));
        };
        if grant.profile_name != profile_name {
            return Err(AutomationError::DevEvalDenied(format!(
                "DevEval grant is bound to disposable profile '{}', not '{profile_name}'",
                grant.profile_name
            )));
        }
        Ok(())
    }

    /// Guard `omasium.call(action_id, ...)` against hard-forbidden namespaces
    /// (`note.*`, `notes.*`, `vault.*`, `setup.vault`, `auth.*`, `ext.*`) for
    /// non-owner callers before broker dispatch.
    pub fn check_action_namespace(&self, action_id: &str) -> Result<(), AutomationError> {
        let lower = action_id.trim().to_ascii_lowercase();
        let is_owner_only_namespace = lower.starts_with("note.")
            || lower.starts_with("notes.")
            || lower.starts_with("vault.")
            || lower == "setup.vault"
            || lower.starts_with("auth.")
            || lower.starts_with("ext.");
        if !self.caller.is_owner() && is_owner_only_namespace {
            return Err(AutomationError::PermissionDenied {
                code: "owner_only_action".to_owned(),
                message: format!(
                    "action '{action_id}' is strictly owner-only and forbidden to {}",
                    self.caller.summary().kind
                ),
            });
        }
        Ok(())
    }
}

/// Abstraction over `omasium-broker::BrokerHost` so Lua workflows and automation
/// scripts dispatch every catalog call through real broker authority checks.
pub trait BrokerDispatcher {
    fn dispatch_action(&mut self, caller: &CallerIdentity, req: &ActionRequest) -> ActionResponse;
}

impl<E: Engine> BrokerDispatcher for BrokerHost<E> {
    fn dispatch_action(&mut self, caller: &CallerIdentity, req: &ActionRequest) -> ActionResponse {
        self.dispatch(caller, req)
    }
}

/// Convert a broker [`ActionResponse`] into `Result<serde_json::Value, AutomationError>`.
pub fn action_response_to_result(
    resp: ActionResponse,
) -> Result<serde_json::Value, AutomationError> {
    match resp.status {
        ActionStatus::Ok => Ok(resp.result.unwrap_or(serde_json::Value::Null)),
        ActionStatus::PendingDecision => {
            let decision_id = resp.decision_id.unwrap_or_else(|| "pending".to_owned());
            let reason = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "human decision required".to_owned());
            Err(AutomationError::PendingDecision {
                decision_id,
                reason,
            })
        }
        ActionStatus::Denied => {
            let (code, message) = resp
                .error
                .map(|e| (e.code, e.message))
                .unwrap_or_else(|| ("denied".to_owned(), "action denied by broker".to_owned()));
            if code == "private_window_forbidden" || code == "private_tab_forbidden" {
                Err(AutomationError::PrivateWindowForbidden)
            } else {
                Err(AutomationError::PermissionDenied { code, message })
            }
        }
        ActionStatus::StaleTarget => {
            let message = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "stale target".to_owned());
            Err(AutomationError::NotFound { locator: message })
        }
        ActionStatus::Timeout => {
            let message = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| "broker action timed out".to_owned());
            Err(AutomationError::Timeout {
                operation: format!("broker.call({})", resp.action),
                failing_check: None,
                elapsed_ms: 0,
                last_reason: message,
            })
        }
        ActionStatus::Disconnected => Err(AutomationError::Cancelled {
            reason: crate::error::CancelReason::UserCancelled,
        }),
        ActionStatus::Unsupported => {
            let message = resp
                .error
                .map(|e| e.message)
                .unwrap_or_else(|| format!("unsupported action '{}'", resp.action));
            Err(AutomationError::Unsupported(message))
        }
    }
}
