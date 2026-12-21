//! Grant ordinary browser controls to a specific local client, retaining its
//! external identity throughout dispatch. A caller-supplied label is never proof.
use super::*;
use omasium_broker::CallerIdentity;
use omasium_protocol::{
    ActionCatalog, ActionResponse, ActionStatus, ApprovalMode, AuthorityRequirement,
    ConfirmationRule,
};
use sha2::{Digest, Sha256};
use shell::trust_surfaces::{ConnectedAgentSession, TrustModalState};
use std::cell::RefCell;

pub(super) const PREF: &str = "supervision.trusted_clients.v1";
const ACTIONS: &[&str] = &[
    "tab.list",
    "tab.open",
    "tab.activate",
    "tab.close",
    "tab.navigate",
    "tab.reload",
    "tab.back",
    "tab.forward",
    "page.snapshot",
    "page.click",
    "page.fill",
    "page.press",
    "page.wait",
    "page.extract_markdown",
];

pub(crate) fn eligible(action: &str) -> bool {
    ACTIONS.contains(&action)
        && ActionCatalog::standard().describe(action).is_some_and(|s| {
            !s.forbids_external_clients
                && !s.human_decision_only
                && (s.authority == AuthorityRequirement::OwnerOrApprovedGrant
                    || (action == "tab.list"
                        && s.authority == AuthorityRequirement::OwnerOrOrganizeGrant))
                && matches!(
                    s.confirmation,
                    ConfirmationRule::None | ConfirmationRule::ExternalApproval
                )
        })
}

pub(crate) fn actions() -> Vec<String> {
    ACTIONS
        .iter()
        .filter(|a| eligible(a))
        .map(|a| a.to_string())
        .collect()
}

#[derive(Clone, Debug)]
pub(crate) struct Peer {
    executable: String,
    digest: String,
}

impl Peer {
    /// Called once per external socket after the kernel's same-UID check.
    /// Limit reusable approval to native Omasium frontends. A generic interpreter
    /// does not identify the script behind it.
    pub(crate) fn from_pid(pid: i32) -> Option<Self> {
        if pid <= 0 {
            return None;
        }
        let path = PathBuf::from(format!("/proc/{pid}/exe"));
        let executable = std::fs::read_link(&path).ok()?;
        if !matches!(
            executable.file_name()?.to_str()?,
            "omasium-ctl" | "omasium-mcp"
        ) {
            return None;
        }
        let mut file = std::fs::File::open(&path).ok()?;
        let mut digest = Sha256::new();
        use std::io::Read;
        let mut block = [0u8; 65536];
        loop {
            let count = file.read(&mut block).ok()?;
            if count == 0 {
                break;
            }
            digest.update(&block[..count]);
        }
        if std::fs::read_link(&path).ok()? != executable {
            return None;
        }
        Some(Self {
            executable: executable.to_str()?.to_owned(),
            digest: digest
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        })
    }
    fn key(&self, client: &str, profile: &str) -> String {
        let material = serde_json::to_vec(&(&self.executable, &self.digest, client, profile))
            .expect("string tuple");
        Sha256::digest(material)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

#[derive(Default)]
struct CurrentAccess {
    transient: BTreeMap<String, String>,
    paused: BTreeSet<String>,
}
#[derive(Default)]
struct AccessBook(RefCell<CurrentAccess>);
impl gpui::Global for AccessBook {}
fn book(cx: &mut App) -> &RefCell<CurrentAccess> {
    if cx.try_global::<AccessBook>().is_none() {
        cx.set_global(AccessBook::default());
    }
    &cx.global::<AccessBook>().0
}

#[derive(Clone)]
pub(crate) struct Pending {
    id: String,
    key: String,
    profile: String,
    tab: TabId,
    label: String,
    executable: Option<String>,
}

#[derive(Default)]
pub(crate) struct Access {
    pub pending: Option<Pending>,
    sessions: BTreeMap<String, String>,
}

type Saved = BTreeMap<String, String>;
fn load(store: &omasium_store::Store) -> Result<Saved, String> {
    match store.get_preference(PREF).map_err(|e| e.to_string())? {
        Some(s) => serde_json::from_str(&s).map_err(|e| e.to_string()),
        None => Ok(Saved::new()),
    }
}

impl Shell {
    fn save_access(&mut self, change: impl FnOnce(&mut Saved)) -> Result<(), String> {
        let now = self.now_wall_ms() as i64;
        let store = self
            .controller
            .store_mut()
            .ok_or("Persistent storage unavailable")?;
        let mut saved = load(store)?;
        change(&mut saved);
        let data = serde_json::to_string(&saved).map_err(|e| e.to_string())?;
        store
            .set_preference(PREF, Some(&data), now)
            .map_err(|e| e.to_string())
    }

    pub(crate) fn review_access(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = match self.controller.store().map(load).transpose() {
            Ok(saved) => saved.unwrap_or_default(),
            Err(err) => {
                self.show_toast(format!("Cannot list approvals. {err}"), window, cx);
                return;
            }
        };
        let bindings = book(cx).borrow();
        let names = |grants: &Saved| {
            let names = grants
                .iter()
                .map(|(key, name)| {
                    if bindings.paused.contains(key) {
                        format!("{name} (paused)")
                    } else {
                        name.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            if names.is_empty() {
                "None".to_owned()
            } else {
                names
            }
        };
        let session_count = bindings.transient.len();
        if saved.is_empty() && session_count == 0 {
            drop(bindings);
            self.show_toast(
                "No agent approvals. Start a request from your CLI or MCP client.",
                window,
                cx,
            );
            return;
        }
        let details = format!(
            "Session · {}\nAlways allowed · {}\n\nOrdinary tabs only · {}\n\nUse Take Over to pause and Hand Back to resume. Disconnect all removes approvals across profiles.",
            names(&bindings.transient),
            names(&saved),
            actions().join(", ")
        );
        drop(bindings);
        let prompt = window.prompt(
            gpui::PromptLevel::Info,
            "Agent approvals",
            Some(&details),
            &[
                gpui::PromptButton::cancel("Close"),
                gpui::PromptButton::ok("Disconnect all"),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if prompt.await == Ok(1) {
                let _ = this.update_in(cx, |shell, window, cx| {
                    shell.disconnect_all_agent_sessions(window, cx)
                });
            }
        })
        .detach();
    }

    /// Chrome shortcuts can replace a decision sheet without invoking
    /// dismiss_overlay. Never keep a hidden request blocking later clients,
    /// or let a stale request dismiss a new prompt or private handoff.
    pub(crate) fn reconcile_approval(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = self.access.pending.as_ref() else {
            return;
        };
        if !matches!(&self.supervision.active_modal,Some(TrustModalState::PairingConsent {decision_id,..}) if decision_id == &p.id)
        {
            self.access.pending = None;
        } else if self.chrome.overlay != Some(OverlayKind::TrustModal) {
            self.supervision.deny_active_modal();
            self.access.pending = None;
            self.sync_broker_private_step();
        } else if self.controller.active_tab_id() != Some(p.tab)
            || self.controller.active_profile_id().as_ulid().to_string() != p.profile
        {
            self.deny_trust_modal(window, cx);
        }
    }

    pub(crate) fn permission_description(&self) -> Option<String> {
        let p = self.access.pending.as_ref()?;
        let exe = p.executable.as_ref()?;
        Some(format!(
            "Allow {exe} using the name {} to read, click, type and manage ordinary tabs across sites in {}. Approve session lasts until you quit Omasium. Always allow also applies after restart.",
            p.label,
            self.controller.active_profile_name()
        ))
    }

    /// Keep a browser-owned decision bound to the displayed client and tab.
    pub(crate) fn accept_access(
        &mut self,
        remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(p) = self.access.pending.clone() else {
            return !remember;
        };
        if !matches!(self.supervision.active_modal.as_ref(),Some(TrustModalState::PairingConsent{decision_id,..}) if decision_id==&p.id)
        {
            return false;
        }
        if self.controller.active_tab_id() != Some(p.tab)
            || self.controller.active_profile_id().as_ulid().to_string() != p.profile
            || self.controller.is_private_workspace_active()
            || self.is_private_step_active()
        {
            self.deny_trust_modal(window, cx);
            self.show_toast("The target changed. Request access again.", window, cx);
            return false;
        }
        let grant_label = format!("{} · {}", p.label, self.controller.active_profile_name());
        if remember {
            if p.executable.is_none() {
                return false;
            }
            if let Err(e) = self.save_access(|map| {
                map.insert(p.key.clone(), grant_label);
            }) {
                self.show_toast(format!("Could not remember access. {e}"), window, cx);
                return false;
            }
        } else {
            book(cx)
                .borrow_mut()
                .transient
                .insert(p.key.clone(), grant_label);
        }
        self.access.sessions.insert(format!("sess-{}", p.id), p.key);
        self.access.pending = None;
        true
    }

    pub(crate) fn pause_access(&mut self, id: &str, pause: bool, cx: &mut Context<Self>) {
        if let Some(key) = self.access.sessions.get(id) {
            let mut active = book(cx).borrow_mut();
            if pause {
                active.paused.insert(key.clone());
                self.cdp_bridge.fail_all_pending("Human took over");
            } else {
                active.paused.remove(key);
            }
        }
    }

    pub(crate) fn revoke_access(
        &mut self,
        id: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = match id {
            Some(id) => match self.access.sessions.get(id) {
                Some(k) => Some(k.clone()),
                None => return true,
            },
            None => None,
        };
        let remove = |k: &String| key.as_ref().is_none_or(|target| target == k);
        if self.controller.store().is_some()
            && let Err(e) = self.save_access(|saved| saved.retain(|k, _| !remove(k)))
        {
            if let Some(k) = key {
                book(cx).borrow_mut().paused.insert(k);
            }
            self.show_toast(format!("Could not forget access. {e}"), window, cx);
            return false;
        }
        let mut active = book(cx).borrow_mut();
        active.transient.retain(|k, _| !remove(k));
        active.paused.retain(|k| !remove(k));
        self.access.sessions.retain(|_, k| !remove(k));
        if id.is_none() {
            self.access.pending = None;
        }
        self.cdp_bridge.fail_all_pending("Agent disconnected");
        true
    }

    /// Return a grant flag for the sync tab dispatcher or a complete response.
    pub(crate) fn external_access(
        &mut self,
        env: &BrokerRequestEnvelope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<bool, Box<ActionResponse>> {
        let CallerIdentity::ExternalClient {
            session_id,
            client_id,
        } = &env.caller
        else {
            return Ok(false);
        };
        let req = &env.request;
        let action = req.action.as_str();
        let denied = |code: &str, why: &str| {
            Box::new(ActionResponse::err(req, ActionStatus::Denied, code, why))
        };
        if matches!(action, "commands" | "describe") {
            return Ok(false);
        }
        let private = self.controller.is_private_workspace_active()
            || self.controller.active_tab().is_some_and(|t| t.is_private)
            || self.is_private_step_active();
        if private {
            if action == "capabilities" {
                return Ok(false);
            }
            return Err(denied(
                "private_window_forbidden",
                "Private browsing and sign-in steps are unavailable",
            ));
        }
        let profile = self.controller.active_profile_id();
        let profile_key = profile.as_ulid().to_string();
        let key = env
            .peer
            .as_ref()
            .map(|p| p.key(client_id, &profile_key))
            .unwrap_or_else(|| format!("{session_id}/{profile_key}"));
        let (paused, transient) = {
            let grants = book(cx).borrow();
            (
                grants.paused.contains(&key),
                grants.transient.contains_key(&key),
            )
        };
        let remembered = env.peer.is_some()
            && self
                .controller
                .store()
                .and_then(|s| load(s).ok())
                .is_some_and(|saved| saved.contains_key(&key));
        let granted = (remembered || transient) && !paused;
        if action == "capabilities" {
            return Ok(granted);
        }
        let pending = self
            .access
            .pending
            .as_ref()
            .filter(|p| p.key == key)
            .and_then(|p| match &self.supervision.active_modal {
                Some(TrustModalState::PairingConsent {
                    decision_id,
                    requested_action,
                    ..
                }) if decision_id == &p.id
                    && self.chrome.overlay == Some(OverlayKind::TrustModal)
                    && Some(p.tab) == self.controller.active_tab_id() =>
                {
                    Some((p, requested_action))
                }
                _ => None,
            });
        let requesting = action == "supervision.request_grant";
        let status = || {
            let scope = match (remembered, transient, env.peer.is_some()) {
                (true, _, _) => "always",
                (_, true, true) => "session",
                (_, true, false) => "connection",
                _ => "none",
            };
            let next_step = if paused {
                "Wait for the owner to choose Hand Back in Omasium."
            } else if granted {
                "Check the target and refresh the page snapshot before continuing with the same client ID, executable and profile."
            } else if pending.is_some() {
                "Choose Approve session or Always allow in Omasium, then retry with the same client ID."
            } else {
                "Call supervision.request_grant or retry with --request-approval using the same client ID."
            };
            let state = if paused {
                "paused"
            } else if granted {
                "ready"
            } else if pending.is_some() {
                "pending"
            } else {
                "unapproved"
            };
            serde_json::json!({
                "handoff_state":state,"refresh_snapshot":granted && req.args.get("wait_ms").is_some(),
                "client_id":client_id, "window_id":self.controller.window_id().to_string(),
                "profile_id":profile_key, "scope":scope, "approved":granted,
                "remembered":remembered, "paused":paused, "pending_decision":pending.is_some(),
                "decision_id":pending.map(|(p,_)| &p.id), "requested_action":pending.map(|(_,action)| action),
                "private_step_active":false, "next_step":next_step,
                "granted_actions":if granted {actions()} else {Vec::new()}
            })
        };
        if action == "supervision.status" {
            return Err(Box::new(ActionResponse::ok(req, status())));
        }
        if paused {
            return Err(denied("agent_paused", "The browser owner took over"));
        }
        if action == "supervision.request_loan"
            && (window.has_active_prompt()
                || self.supervision.active_modal.is_some()
                || self.chrome.overlay.is_some())
        {
            return Err(denied(
                "decision_busy",
                "Finish the current browser dialog first",
            ));
        }
        if action == "supervision.request_loan" || action == "loan.read" {
            return Ok(false);
        }
        let requested = if requesting {
            req.args
                .get("requested_action")
                .and_then(|a| a.as_str())
                .unwrap_or("page.snapshot")
        } else {
            action
        };
        if !eligible(requested) {
            return Err(denied(
                "owner_only",
                "This action is outside agent browsing access",
            ));
        }
        let tab = self
            .controller
            .active_tab_id()
            .ok_or_else(|| denied("no_active_tab", "Choose an ordinary tab first"))?;
        let target = req
            .target
            .tab_id
            .as_deref()
            .or_else(|| req.args.get("tab_id").and_then(|v| v.as_str()));
        if let Some(raw) = target {
            let selected = raw
                .parse::<TabId>()
                .ok()
                .and_then(|tid| self.controller.tab(tid))
                .filter(|t| {
                    t.window_id == self.controller.window_id()
                        && !t.is_private
                        && t.profile_id == profile
                })
                .ok_or_else(|| {
                    denied("wrong_profile", "The selected tab is outside this profile")
                })?;
            if selected.id != tab
                && (requesting
                    || !granted
                    || matches!(action, "tab.reload" | "tab.back" | "tab.forward"))
            {
                return Err(denied("inactive_target", "Select this tab first"));
            }
        }
        if !granted {
            let window_id = self.controller.window_id().to_string();
            let waiting = |id: String| {
                let mut response = ActionResponse::pending_decision(
                    req,
                    id,
                    "Choose Approve session or Always allow in Omasium. Check supervision.status and retry with the same client ID.",
                );
                response.target.window_id = Some(window_id.clone());
                if let Some(error) = response.error.as_mut() {
                    error.details = Some(serde_json::json!({
                        "status_action":"supervision.status", "client_id":client_id,
                        "window_id":window_id, "can_remember":env.peer.is_some(),
                    }));
                }
                Box::new(response)
            };
            if let Some((p, _)) = pending {
                return Err(waiting(p.id.clone()));
            }
            if !requesting && req.approval_mode != ApprovalMode::RequestApproval {
                return Err(denied(
                    "approval_required",
                    "Call supervision.request_grant or retry with --request-approval. Check supervision.status using the same client ID.",
                ));
            }
            if window.has_active_prompt()
                || self.supervision.active_modal.is_some()
                || self.chrome.overlay.is_some()
            {
                return Err(denied(
                    "decision_busy",
                    "Finish the current browser dialog first",
                ));
            }
            let reason = req
                .args
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect();
            let id = self.open_pairing_consent_modal(
                client_id.clone(),
                requested.to_owned(),
                reason,
                window,
                cx,
            );
            self.access.pending = Some(Pending {
                id: id.clone(),
                key,
                profile: profile_key,
                tab,
                label: client_id.clone(),
                executable: env.peer.as_ref().map(|p| p.executable.clone()),
            });
            return Err(waiting(id));
        }
        if requesting {
            return Err(Box::new(ActionResponse::ok(req, status())));
        }
        if matches!(action, "tab.open" | "tab.navigate") {
            let dest = req
                .args
                .get("url")
                .and_then(|v| v.as_str())
                .and_then(|v| url::Url::parse(v).ok());
            if !dest.is_some_and(|u| {
                matches!(u.scheme(), "http" | "https")
                    && u.username().is_empty()
                    && u.password().is_none()
            }) || req.args.get("route").and_then(|v| v.as_bool()) == Some(true)
            {
                return Err(denied(
                    "unsupported_destination",
                    "Choose an HTTP or HTTPS address in the approved profile",
                ));
            }
        }
        if is_live_automation_action(action)
            && let Some(raw) = target
        {
            self.check_agent_view(raw, req)?;
        }
        if is_live_automation_action(action)
            && target.is_none()
            && !self.committed_address().starts_with("https://")
            && !self.committed_address().starts_with("http://")
        {
            return Err(denied("internal_page", "Choose a web page"));
        }
        self.show_agent_banner(&key, client_id, tab, remembered);
        Ok(true)
    }

    fn check_agent_view(
        &self,
        raw: &str,
        req: &omasium_protocol::ActionRequest,
    ) -> Result<bool, Box<ActionResponse>> {
        if raw
            .parse::<TabId>()
            .ok()
            .and_then(|tid| self.controller.tab(tid))
            .is_some_and(|t| {
                t.current_url.starts_with("https://") || t.current_url.starts_with("http://")
            })
        {
            Ok(true)
        } else {
            Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::Denied,
                "internal_page",
                "Choose a web page",
            )))
        }
    }

    fn show_agent_banner(&mut self, key: &str, label: &str, tab: TabId, remembered: bool) {
        let id = self
            .access
            .sessions
            .iter()
            .find(|(_, k)| *k == key)
            .map(|(id, _)| id.clone())
            .unwrap_or_else(|| format!("agent-{}", &key[..key.len().min(20)]));
        self.access.sessions.insert(id.clone(), key.into());
        if self
            .supervision
            .session_for_tab(tab)
            .is_some_and(|s| s.session_id == id)
        {
            return;
        }
        self.supervision.upsert_session(ConnectedAgentSession {
            session_id: id,
            client_label: label.into(),
            tab_id: tab,
            origin: host_from_url(self.committed_address()),
            state: omasium_omarchy::SessionActivityState::Working {
                summary: if remembered {
                    "Always allowed"
                } else {
                    "Session approved"
                }
                .into(),
            },
            loan_preview: None,
            loan_duration: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persistent_grants_require_the_same_application_name_and_profile() {
        let mut peer = Peer {
            executable: "/usr/bin/omasium-mcp".into(),
            digest: "build1".into(),
        };
        let key = peer.key("test-agent", "Main");
        assert_ne!(key, peer.key("other", "Main"));
        assert_ne!(key, peer.key("test-agent", "Studio"));
        peer.digest = "build2".into();
        assert_ne!(key, peer.key("test-agent", "Main"));
        for action in ACTIONS {
            assert!(eligible(action), "{action}");
        }
        for action in [
            "page.eval",
            "supervision.decision_approve",
            "vault.pick",
            "auth.passkey",
            "note.read",
            "workflow.run",
            "window.open_private",
            "sync.export",
        ] {
            assert!(!eligible(action));
        }
    }
}
