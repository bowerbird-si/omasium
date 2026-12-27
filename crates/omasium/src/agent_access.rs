//! Grant ordinary browser controls to a specific local client, retaining its
//! external identity throughout dispatch. A caller-supplied label is never proof.
use super::*;
use omasium_broker::CallerIdentity;
use omasium_protocol::{
    ActionCatalog, ActionResponse, ActionStatus, ApprovalMode, AuthorityRequirement,
    ConfirmationRule,
};
use sha2::{Digest, Sha256};
use shell::automation_bridge::{
    CANVAS_VIEW_MAX_HEIGHT, CANVAS_VIEW_MAX_WIDTH, CanvasRegionProbe, FileInputProbe,
    ValidatedLocalFile, attach_single_file_via_cdp, capture_canvas_in_memory, probe_canvas_region,
    probe_file_input, validate_regular_file_choice,
};
use shell::trust_surfaces::{ConnectedAgentSession, GrantScope, TrustModalState};
use std::cell::RefCell;
use std::time::{Duration, Instant};

const ONE_SHOT_CONSENT_TTL: Duration = Duration::from_secs(60);
const SESSION_GRANT_TTL_MS: u64 = 24 * 60 * 60 * 1000;

pub(super) const PREF: &str = "supervision.trusted_clients.v1";
pub(super) const SESSION_PREF: &str = "supervision.session_clients.v1";
pub(super) const ORGANIZE_PREF: &str = "supervision.trusted_organize_clients.v1";
pub(super) const ORGANIZE_SESSION_PREF: &str = "supervision.session_organize_clients.v1";

const ACTIONS: &[&str] = &[
    "tab.list",
    "tab.open",
    "tab.activate",
    "tab.close",
    "tab.navigate",
    "tab.reload",
    "tab.back",
    "tab.forward",
    "page.origin",
    "page.snapshot",
    "page.read_text",
    "page.select_option",
    "page.click",
    "page.fill",
    "page.press",
    "page.wait",
    "page.extract_markdown",
];

/// Metadata-only tab & rail folder organization actions gated behind the
/// explicit "Organize tabs and folders" grant (`docs/organization.md` §6).
///
/// Intentionally excludes `folder.delete` (deleting a pinned folder drops cold
/// pins), page content reads/clicks, cookies, notes, vault, and Private tabs.
const ORGANIZE_ACTIONS: &[&str] = &[
    "tab.list",
    "organization.snapshot",
    "folder.create",
    "folder.rename",
    "folder.move",
    "folder.reorder",
    "folder.toggle",
    "tab.move",
    "tab.reorder",
    "organization.apply",
    "organization.undo",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExternalAccessOutcome {
    pub browse: bool,
    pub organize: bool,
    pub client_key: Option<String>,
}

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

pub(crate) fn eligible_organize(action: &str) -> bool {
    ORGANIZE_ACTIONS.contains(&action)
        && ActionCatalog::standard().describe(action).is_some_and(|s| {
            !s.forbids_external_clients
                && !s.human_decision_only
                && s.authority == AuthorityRequirement::OwnerOrOrganizeGrant
                && matches!(
                    s.confirmation,
                    ConfirmationRule::None | ConfirmationRule::ExternalApproval
                )
        })
}

pub(crate) fn is_organize_only(action: &str) -> bool {
    eligible_organize(action) && !eligible(action)
}

pub(crate) fn actions() -> Vec<String> {
    ACTIONS
        .iter()
        .filter(|a| eligible(a))
        .map(|a| a.to_string())
        .collect()
}

pub(crate) fn organize_actions() -> Vec<String> {
    ORGANIZE_ACTIONS
        .iter()
        .filter(|a| eligible_organize(a))
        .map(|a| a.to_string())
        .collect()
}

pub(crate) fn granted_actions_for(browse: bool, organize: bool) -> Vec<String> {
    let mut out = Vec::new();
    if browse {
        out.extend(actions());
    }
    if organize {
        for act in organize_actions() {
            if !out.contains(&act) {
                out.push(act);
            }
        }
    }
    out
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
    transient_organize: BTreeMap<String, String>,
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
    /// Active tab when the consent sheet opened.
    tab: TabId,
    /// Intended target tab (may be an inactive ordinary tab in the same profile).
    target_tab: TabId,
    label: String,
    executable: Option<String>,
    grant_scope: GrantScope,
}

/// Strictly bound one-shot grant for a single region-limited in-memory `<canvas>` view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CanvasViewGrant {
    pub client_key: String,
    pub tab_id: TabId,
    pub origin: String,
    pub document_revision: u64,
    pub canvas_node_id: String,
    pub clip_x: i32,
    pub clip_y: i32,
    pub clip_width: u32,
    pub clip_height: u32,
    pub created_at: Instant,
}

impl CanvasViewGrant {
    #[must_use]
    pub fn matches_and_valid(
        &self,
        client_key: &str,
        tab_id: TabId,
        origin: &str,
        document_revision: u64,
        probe: &CanvasRegionProbe,
        now: Instant,
    ) -> bool {
        now.saturating_duration_since(self.created_at) <= ONE_SHOT_CONSENT_TTL
            && self.client_key == client_key
            && self.tab_id == tab_id
            && self.origin.eq_ignore_ascii_case(origin)
            && self.document_revision == document_revision
            && self.canvas_node_id == probe.canvas_node_id
            && self.clip_x == probe.clip_x
            && self.clip_y == probe.clip_y
            && self.clip_width == probe.clip_width
            && self.clip_height == probe.clip_height
    }
}

/// Pending human decision for a region-limited `<canvas>` view modal.
#[derive(Clone, Debug)]
pub(crate) struct PendingCanvasConsent {
    pub decision_id: String,
    pub client_key: String,
    pub profile: String,
    pub tab_id: TabId,
    pub origin: String,
    pub document_revision: u64,
    pub probe: CanvasRegionProbe,
}

/// Strictly bound one-shot grant for attaching a single human-picked regular file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SingleFileGrant {
    pub client_key: String,
    pub tab_id: TabId,
    pub origin: String,
    pub document_revision: u64,
    pub element_node_id: String,
    pub file: ValidatedLocalFile,
    pub created_at: Instant,
}

impl SingleFileGrant {
    #[must_use]
    pub fn matches_and_valid(
        &self,
        client_key: &str,
        tab_id: TabId,
        origin: &str,
        document_revision: u64,
        element_node_id: &str,
        now: Instant,
    ) -> bool {
        now.saturating_duration_since(self.created_at) <= ONE_SHOT_CONSENT_TTL
            && self.client_key == client_key
            && self.tab_id == tab_id
            && self.origin.eq_ignore_ascii_case(origin)
            && self.document_revision == document_revision
            && self.element_node_id == element_node_id
    }
}

/// Pending human decision for a one-file user-picker modal.
#[derive(Clone, Debug)]
pub(crate) struct PendingFilePickerConsent {
    pub decision_id: String,
    pub client_key: String,
    pub profile: String,
    pub tab_id: TabId,
    pub origin: String,
    pub document_revision: u64,
    pub probe: FileInputProbe,
    pub chosen_file: Option<ValidatedLocalFile>,
}

#[derive(Default)]
pub(crate) struct Access {
    pub pending: Option<Pending>,
    pub pending_canvas: Option<PendingCanvasConsent>,
    pub canvas_grants: Vec<CanvasViewGrant>,
    pub pending_file: Option<PendingFilePickerConsent>,
    pub file_grants: Vec<SingleFileGrant>,
    pub cancelled_file_pickers: BTreeSet<(String, TabId, String)>,
    /// Tracks which external client key owns each `organization.apply` batch so
    /// external `organization.undo` is strictly limited to the client's own batches.
    pub client_org_batches: BTreeMap<omasium_core::BatchId, String>,
    sessions: BTreeMap<String, String>,
}

impl Access {
    pub fn take_matching_canvas_grant(
        &mut self,
        client_key: &str,
        tab_id: TabId,
        origin: &str,
        document_revision: u64,
        probe: &CanvasRegionProbe,
        now: Instant,
    ) -> Option<CanvasViewGrant> {
        self.canvas_grants
            .retain(|g| now.saturating_duration_since(g.created_at) <= ONE_SHOT_CONSENT_TTL);
        let idx = self.canvas_grants.iter().position(|g| {
            g.matches_and_valid(client_key, tab_id, origin, document_revision, probe, now)
        })?;
        Some(self.canvas_grants.remove(idx))
    }

    pub fn take_matching_file_grant(
        &mut self,
        client_key: &str,
        tab_id: TabId,
        origin: &str,
        document_revision: u64,
        element_node_id: &str,
        now: Instant,
    ) -> Option<SingleFileGrant> {
        self.file_grants
            .retain(|g| now.saturating_duration_since(g.created_at) <= ONE_SHOT_CONSENT_TTL);
        let idx = self.file_grants.iter().position(|g| {
            g.matches_and_valid(
                client_key,
                tab_id,
                origin,
                document_revision,
                element_node_id,
                now,
            )
        })?;
        Some(self.file_grants.remove(idx))
    }

    pub fn invalidate_scoped_grants_for(&mut self, key: Option<&str>) {
        let drop_key = |k: &str| key.is_none_or(|target| target == k);
        self.canvas_grants.retain(|g| !drop_key(&g.client_key));
        self.file_grants.retain(|g| !drop_key(&g.client_key));
        if self
            .pending_canvas
            .as_ref()
            .is_some_and(|p| drop_key(&p.client_key))
        {
            self.pending_canvas = None;
        }
        if self
            .pending_file
            .as_ref()
            .is_some_and(|p| drop_key(&p.client_key))
        {
            self.pending_file = None;
        }
    }
}

type Saved = BTreeMap<String, String>;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PersistedSessionGrant {
    label: String,
    expires_at_ms: u64,
}

type SavedSessions = BTreeMap<String, PersistedSessionGrant>;

fn load_pref(store: &omasium_store::Store, pref: &str) -> Result<Saved, String> {
    match store.get_preference(pref).map_err(|e| e.to_string())? {
        Some(s) => serde_json::from_str(&s).map_err(|e| e.to_string()),
        None => Ok(Saved::new()),
    }
}

fn load_sessions_pref(
    store: &omasium_store::Store,
    pref: &str,
    now_ms: u64,
) -> Result<SavedSessions, String> {
    let mut sessions: SavedSessions = match store.get_preference(pref).map_err(|e| e.to_string())? {
        Some(s) => serde_json::from_str(&s).map_err(|e| e.to_string())?,
        None => SavedSessions::new(),
    };
    sessions.retain(|_, grant| grant.expires_at_ms > now_ms);
    Ok(sessions)
}

fn save_sessions_pref_at(
    store: &mut omasium_store::Store,
    pref: &str,
    now_ms: u64,
    change: impl FnOnce(&mut SavedSessions),
) -> Result<(), String> {
    let mut sessions = load_sessions_pref(store, pref, now_ms)?;
    change(&mut sessions);
    sessions.retain(|_, grant| grant.expires_at_ms > now_ms);
    let data = serde_json::to_string(&sessions).map_err(|e| e.to_string())?;
    store
        .set_preference(pref, Some(&data), now_ms as i64)
        .map_err(|e| e.to_string())
}

fn load(store: &omasium_store::Store) -> Result<Saved, String> {
    load_pref(store, PREF)
}

fn load_sessions(store: &omasium_store::Store, now_ms: u64) -> Result<SavedSessions, String> {
    load_sessions_pref(store, SESSION_PREF, now_ms)
}

fn load_organize(store: &omasium_store::Store) -> Result<Saved, String> {
    load_pref(store, ORGANIZE_PREF)
}

fn load_organize_sessions(
    store: &omasium_store::Store,
    now_ms: u64,
) -> Result<SavedSessions, String> {
    load_sessions_pref(store, ORGANIZE_SESSION_PREF, now_ms)
}

#[cfg(test)]
fn save_sessions_at(
    store: &mut omasium_store::Store,
    now_ms: u64,
    change: impl FnOnce(&mut SavedSessions),
) -> Result<(), String> {
    save_sessions_pref_at(store, SESSION_PREF, now_ms, change)
}

struct ScopedConsentContext {
    client_key: String,
    client_label: String,
    tab_id: TabId,
    view_id: omasium_engine::ViewId,
    origin: String,
    doc_rev: u64,
    profile_key: String,
    is_owner: bool,
}

impl Shell {
    fn save_pref(&mut self, pref: &str, change: impl FnOnce(&mut Saved)) -> Result<(), String> {
        let now = self.now_wall_ms() as i64;
        let store = self
            .controller
            .store_mut()
            .ok_or("Persistent storage unavailable")?;
        let mut saved = load_pref(store, pref)?;
        change(&mut saved);
        let data = serde_json::to_string(&saved).map_err(|e| e.to_string())?;
        store
            .set_preference(pref, Some(&data), now)
            .map_err(|e| e.to_string())
    }

    fn save_sessions_pref(
        &mut self,
        pref: &str,
        change: impl FnOnce(&mut SavedSessions),
    ) -> Result<(), String> {
        let now = self.now_wall_ms();
        let store = self
            .controller
            .store_mut()
            .ok_or("Persistent storage unavailable")?;
        save_sessions_pref_at(store, pref, now, change)
    }

    pub(crate) fn review_access(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now_ms = self.now_wall_ms();
        let saved = match self.controller.store().map(load).transpose() {
            Ok(saved) => saved.unwrap_or_default(),
            Err(err) => {
                self.show_toast(format!("Cannot list approvals. {err}"), window, cx);
                return;
            }
        };
        let saved_org = match self.controller.store().map(load_organize).transpose() {
            Ok(saved) => saved.unwrap_or_default(),
            Err(err) => {
                self.show_toast(format!("Cannot list organize approvals. {err}"), window, cx);
                return;
            }
        };
        let persisted_sessions = self
            .controller
            .store()
            .and_then(|s| load_sessions(s, now_ms).ok())
            .unwrap_or_default();
        let persisted_org_sessions = self
            .controller
            .store()
            .and_then(|s| load_organize_sessions(s, now_ms).ok())
            .unwrap_or_default();
        let bindings = book(cx).borrow();
        let mut session_grants: Saved = persisted_sessions
            .into_iter()
            .map(|(k, v)| (k, v.label))
            .collect();
        for (k, v) in &bindings.transient {
            session_grants.entry(k.clone()).or_insert_with(|| v.clone());
        }
        let mut org_session_grants: Saved = persisted_org_sessions
            .into_iter()
            .map(|(k, v)| (k, v.label))
            .collect();
        for (k, v) in &bindings.transient_organize {
            org_session_grants
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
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
        if saved.is_empty()
            && session_grants.is_empty()
            && saved_org.is_empty()
            && org_session_grants.is_empty()
        {
            drop(bindings);
            self.show_toast(
                "No agent approvals. Start a request from your CLI or MCP client.",
                window,
                cx,
            );
            return;
        }
        let details = format!(
            "Browsing · Session (24h): {}\nBrowsing · Always allowed: {}\nOrganize tabs & folders · Session (24h): {}\nOrganize tabs & folders · Always allowed: {}\n\nUse Take Over to pause and Hand Back to resume. Disconnect all removes all approvals across profiles.",
            names(&session_grants),
            names(&saved),
            names(&org_session_grants),
            names(&saved_org),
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

    fn pending_target_still_valid(&self, p: &Pending) -> bool {
        let profile = self.controller.active_profile_id();
        if profile.as_ulid().to_string() != p.profile
            || self.controller.is_private_workspace_active()
        {
            return false;
        }
        if p.grant_scope == GrantScope::Organize {
            return true;
        }
        let target_ok = self.controller.tab(p.target_tab).is_some_and(|t| {
            t.window_id == self.controller.window_id() && !t.is_private && t.profile_id == profile
        });
        if !target_ok {
            return false;
        }
        let active = self.controller.active_tab_id();
        active == Some(p.tab) || active == Some(p.target_tab)
    }

    fn current_tab_binding(&self, tab_id: TabId) -> Option<(String, u64)> {
        let tab = self.controller.tab(tab_id)?;
        if tab.window_id != self.controller.window_id()
            || tab.is_private
            || tab.profile_id != self.controller.active_profile_id()
        {
            return None;
        }
        let origin = omasium_automation::redact_url_origin(&tab.current_url);
        let doc_rev = tab
            .view_id
            .and_then(|vid| self.views.get(&vid))
            .map_or(1, |v| v.document_id().max(1));
        Some((origin, doc_rev))
    }

    /// Chrome shortcuts can replace a decision sheet without invoking
    /// dismiss_overlay. Never keep a hidden request blocking later clients,
    /// or let a stale request dismiss a new prompt or private handoff.
    pub(crate) fn reconcile_approval(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.access.pending.clone() {
            if !matches!(&self.supervision.active_modal,Some(TrustModalState::PairingConsent {decision_id,..}) if decision_id == &p.id)
            {
                self.access.pending = None;
            } else if self.chrome.overlay != Some(OverlayKind::TrustModal) {
                self.supervision.deny_active_modal();
                self.access.pending = None;
                self.sync_broker_private_step();
            } else if !self.pending_target_still_valid(&p) {
                self.deny_trust_modal(window, cx);
            }
        }
        if let Some(pc) = self.access.pending_canvas.clone() {
            let modal_matches = matches!(
                &self.supervision.active_modal,
                Some(TrustModalState::CanvasViewConsent { decision_id, .. }) if decision_id == &pc.decision_id
            );
            let binding_ok = self.controller.active_profile_id().as_ulid().to_string()
                == pc.profile
                && self.current_tab_binding(pc.tab_id).is_some_and(|(o, rev)| {
                    o.eq_ignore_ascii_case(&pc.origin) && rev == pc.document_revision
                });
            if !modal_matches {
                self.access.pending_canvas = None;
            } else if self.chrome.overlay != Some(OverlayKind::TrustModal) {
                self.supervision.deny_active_modal();
                self.access.pending_canvas = None;
                self.sync_broker_private_step();
            } else if !binding_ok {
                self.deny_trust_modal(window, cx);
            }
        }
        if let Some(pf) = self.access.pending_file.clone() {
            let modal_matches = matches!(
                &self.supervision.active_modal,
                Some(TrustModalState::FilePickerConsent { decision_id, .. }) if decision_id == &pf.decision_id
            );
            let binding_ok = self.controller.active_profile_id().as_ulid().to_string()
                == pf.profile
                && self.current_tab_binding(pf.tab_id).is_some_and(|(o, rev)| {
                    o.eq_ignore_ascii_case(&pf.origin) && rev == pf.document_revision
                });
            if !modal_matches {
                self.access.pending_file = None;
            } else if self.chrome.overlay != Some(OverlayKind::TrustModal) {
                self.supervision.deny_active_modal();
                self.access.pending_file = None;
                self.sync_broker_private_step();
            } else if !binding_ok {
                self.deny_trust_modal(window, cx);
            }
        }
    }

    pub(crate) fn permission_description(&self) -> Option<String> {
        let p = self.access.pending.as_ref()?;
        let exe = p.executable.as_ref()?;
        Some(match p.grant_scope {
            GrantScope::Browse => format!(
                "Allow {exe} using the name {} to read, click, type and manage ordinary tabs across sites in {}. Approve session lasts 24 hours (including restarts) unless disconnected. Always allow persists permanently.",
                p.label,
                self.controller.active_profile_name()
            ),
            GrantScope::Organize => format!(
                "Allow {exe} using the name {} to inspect tab metadata and organize ordinary tabs and rail folders in {} (no page content, cookies, notes, vault or Private tabs). Approve session lasts 24 hours (including restarts) unless disconnected. Always allow persists permanently.",
                p.label,
                self.controller.active_profile_name()
            ),
        })
    }

    /// Keep a browser-owned decision bound to the displayed client and tab.
    pub(crate) fn accept_access(
        &mut self,
        remember: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(pc) = self.access.pending_canvas.clone() {
            if remember {
                // Canvas views are strictly one-shot, never "Always allow".
                return false;
            }
            if !matches!(
                self.supervision.active_modal.as_ref(),
                Some(TrustModalState::CanvasViewConsent { decision_id, .. }) if decision_id == &pc.decision_id
            ) {
                return false;
            }
            let binding_ok = self.controller.active_profile_id().as_ulid().to_string()
                == pc.profile
                && !self.controller.is_private_workspace_active()
                && !self.is_private_step_active()
                && self.current_tab_binding(pc.tab_id).is_some_and(|(o, rev)| {
                    o.eq_ignore_ascii_case(&pc.origin) && rev == pc.document_revision
                });
            if !binding_ok {
                self.deny_trust_modal(window, cx);
                self.show_toast(
                    "The canvas target changed. Request access again.",
                    window,
                    cx,
                );
                return false;
            }
            self.access.canvas_grants.push(CanvasViewGrant {
                client_key: pc.client_key.clone(),
                tab_id: pc.tab_id,
                origin: pc.origin,
                document_revision: pc.document_revision,
                canvas_node_id: pc.probe.canvas_node_id,
                clip_x: pc.probe.clip_x,
                clip_y: pc.probe.clip_y,
                clip_width: pc.probe.clip_width,
                clip_height: pc.probe.clip_height,
                created_at: Instant::now(),
            });
            self.access
                .sessions
                .insert(format!("sess-{}", pc.decision_id), pc.client_key);
            self.access.pending_canvas = None;
            return true;
        }
        if let Some(pf) = self.access.pending_file.clone() {
            if remember {
                // File picker grants are strictly one-file and one-shot, never "Always allow".
                return false;
            }
            if !matches!(
                self.supervision.active_modal.as_ref(),
                Some(TrustModalState::FilePickerConsent { decision_id, .. }) if decision_id == &pf.decision_id
            ) {
                return false;
            }
            let Some(file) = pf.chosen_file.clone() else {
                self.show_toast("Choose a single local file first.", window, cx);
                return false;
            };
            let binding_ok = self.controller.active_profile_id().as_ulid().to_string()
                == pf.profile
                && !self.controller.is_private_workspace_active()
                && !self.is_private_step_active()
                && self.current_tab_binding(pf.tab_id).is_some_and(|(o, rev)| {
                    o.eq_ignore_ascii_case(&pf.origin) && rev == pf.document_revision
                });
            if !binding_ok {
                self.deny_trust_modal(window, cx);
                self.show_toast("The file input target changed. Request again.", window, cx);
                return false;
            }
            self.access.file_grants.push(SingleFileGrant {
                client_key: pf.client_key.clone(),
                tab_id: pf.tab_id,
                origin: pf.origin,
                document_revision: pf.document_revision,
                element_node_id: pf.probe.element_node_id.clone(),
                file,
                created_at: Instant::now(),
            });
            self.access.cancelled_file_pickers.remove(&(
                pf.client_key.clone(),
                pf.tab_id,
                pf.probe.element_node_id,
            ));
            self.access
                .sessions
                .insert(format!("sess-{}", pf.decision_id), pf.client_key);
            self.access.pending_file = None;
            return true;
        }
        let Some(p) = self.access.pending.clone() else {
            return !remember;
        };
        if !matches!(self.supervision.active_modal.as_ref(),Some(TrustModalState::PairingConsent{decision_id,..}) if decision_id==&p.id)
        {
            return false;
        }
        if !self.pending_target_still_valid(&p)
            || self.controller.is_private_workspace_active()
            || self.is_private_step_active()
        {
            self.deny_trust_modal(window, cx);
            self.show_toast("The target changed. Request access again.", window, cx);
            return false;
        }
        let grant_label = format!("{} · {}", p.label, self.controller.active_profile_name());
        let (perm_pref, sess_pref) = match p.grant_scope {
            GrantScope::Browse => (PREF, SESSION_PREF),
            GrantScope::Organize => (ORGANIZE_PREF, ORGANIZE_SESSION_PREF),
        };
        if remember {
            if p.executable.is_none() {
                return false;
            }
            if let Err(e) = self.save_pref(perm_pref, |map| {
                map.insert(p.key.clone(), grant_label);
            }) {
                self.show_toast(format!("Could not remember access. {e}"), window, cx);
                return false;
            }
        } else {
            {
                let mut grants = book(cx).borrow_mut();
                match p.grant_scope {
                    GrantScope::Browse => {
                        grants.transient.insert(p.key.clone(), grant_label.clone());
                    }
                    GrantScope::Organize => {
                        grants
                            .transient_organize
                            .insert(p.key.clone(), grant_label.clone());
                    }
                }
            }
            if p.executable.is_some() && self.controller.store().is_some() {
                let expires_at_ms = self.now_wall_ms().saturating_add(SESSION_GRANT_TTL_MS);
                let _ = self.save_sessions_pref(sess_pref, |map| {
                    map.insert(
                        p.key.clone(),
                        PersistedSessionGrant {
                            label: grant_label,
                            expires_at_ms,
                        },
                    );
                });
            }
        }
        self.access.sessions.insert(format!("sess-{}", p.id), p.key);
        self.access.pending = None;
        true
    }

    pub(crate) fn pause_access(&mut self, id: &str, pause: bool, cx: &mut Context<Self>) {
        if let Some(key) = self.access.sessions.get(id).cloned() {
            let mut active = book(cx).borrow_mut();
            if pause {
                active.paused.insert(key.clone());
                drop(active);
                self.access.invalidate_scoped_grants_for(Some(&key));
                self.cdp_bridge.fail_all_pending("Human took over");
            } else {
                active.paused.remove(&key);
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
        if self.controller.store().is_some() {
            for pref in [PREF, ORGANIZE_PREF] {
                if let Err(e) = self.save_pref(pref, |saved| saved.retain(|k, _| !remove(k))) {
                    if let Some(k) = key {
                        book(cx).borrow_mut().paused.insert(k);
                    }
                    self.show_toast(format!("Could not forget access. {e}"), window, cx);
                    return false;
                }
            }
            for pref in [SESSION_PREF, ORGANIZE_SESSION_PREF] {
                if let Err(e) =
                    self.save_sessions_pref(pref, |saved| saved.retain(|k, _| !remove(k)))
                {
                    if let Some(k) = key {
                        book(cx).borrow_mut().paused.insert(k);
                    }
                    self.show_toast(format!("Could not forget session access. {e}"), window, cx);
                    return false;
                }
            }
        }
        let mut active = book(cx).borrow_mut();
        active.transient.retain(|k, _| !remove(k));
        active.transient_organize.retain(|k, _| !remove(k));
        active.paused.retain(|k| !remove(k));
        self.access.sessions.retain(|_, k| !remove(k));
        self.access.invalidate_scoped_grants_for(key.as_deref());
        if id.is_none() {
            self.access.pending = None;
            self.access.cancelled_file_pickers.clear();
        }
        self.cdp_bridge.fail_all_pending("Agent disconnected");
        true
    }

    /// Record explicit user cancellation of a pending file-picker consent modal.
    pub(crate) fn record_denied_scoped_consent(&mut self) {
        if let Some(pf) = self.access.pending_file.take() {
            self.access.cancelled_file_pickers.insert((
                pf.client_key,
                pf.tab_id,
                pf.probe.element_node_id,
            ));
        }
        self.access.pending_canvas = None;
    }

    /// Open GPUI's native single-file OS picker for the active `FilePickerConsent` modal
    /// and update the modal with the chosen regular file's exact name and byte size.
    pub(crate) fn pick_file_for_trust_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pf) = self.access.pending_file.clone() else {
            return;
        };
        let decision_id = pf.decision_id.clone();
        let prompt = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose one local file to attach".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let picked = match prompt.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let _ = this.update_in(cx, |shell, window, cx| {
                let Some(active) = shell.access.pending_file.as_mut() else {
                    return;
                };
                if active.decision_id != decision_id {
                    return;
                }
                let Some(path) = picked else {
                    // User cancelled OS picker — keep modal open so they can retry or Cancel.
                    shell.show_toast("File selection cancelled.", window, cx);
                    cx.notify();
                    return;
                };
                match validate_regular_file_choice(&path) {
                    Ok(validated) => {
                        let name = validated.file_name.clone();
                        let size = validated.size_bytes;
                        active.chosen_file = Some(validated);
                        shell
                            .supervision
                            .set_file_picker_choice(&decision_id, name, size);
                        cx.notify();
                    }
                    Err(err) => {
                        shell.show_toast(err, window, cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Return granted browse/organize flags and verified client key, or a complete response.
    pub(crate) fn external_access(
        &mut self,
        env: &BrokerRequestEnvelope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<ExternalAccessOutcome, Box<ActionResponse>> {
        let CallerIdentity::ExternalClient {
            session_id,
            client_id,
        } = &env.caller
        else {
            return Ok(ExternalAccessOutcome::default());
        };
        let req = &env.request;
        let action = req.action.as_str();
        let denied = |code: &str, why: &str| {
            Box::new(ActionResponse::err(req, ActionStatus::Denied, code, why))
        };
        if matches!(action, "commands" | "describe") {
            return Ok(ExternalAccessOutcome::default());
        }
        let private_window = self.controller.is_private_workspace_active()
            || self.controller.active_tab().is_some_and(|t| t.is_private);
        if private_window {
            if action == "capabilities" {
                return Ok(ExternalAccessOutcome::default());
            }
            return Err(denied(
                "private_window_forbidden",
                "Private browsing and sign-in steps are unavailable",
            ));
        }
        let private_step = self.is_private_step_active();
        let profile = self.controller.active_profile_id();
        let profile_key = profile.as_ulid().to_string();
        let key = env
            .peer
            .as_ref()
            .map(|p| p.key(client_id, &profile_key))
            .unwrap_or_else(|| format!("{session_id}/{profile_key}"));
        let (paused, transient_browse, transient_organize) = {
            let grants = book(cx).borrow();
            (
                grants.paused.contains(&key),
                grants.transient.contains_key(&key),
                grants.transient_organize.contains_key(&key),
            )
        };
        let now_ms = self.now_wall_ms();
        let remembered = env.peer.is_some()
            && self
                .controller
                .store()
                .and_then(|s| load(s).ok())
                .is_some_and(|saved| saved.contains_key(&key));
        let persisted_session = env.peer.is_some()
            && self
                .controller
                .store()
                .and_then(|s| load_sessions(s, now_ms).ok())
                .is_some_and(|saved| saved.contains_key(&key));
        let browse_session_active = transient_browse || persisted_session;
        let browse_granted = (remembered || browse_session_active) && !paused;

        let organize_remembered = env.peer.is_some()
            && self
                .controller
                .store()
                .and_then(|s| load_organize(s).ok())
                .is_some_and(|saved| saved.contains_key(&key));
        let persisted_organize_session = env.peer.is_some()
            && self
                .controller
                .store()
                .and_then(|s| load_organize_sessions(s, now_ms).ok())
                .is_some_and(|saved| saved.contains_key(&key));
        let organize_session_active = transient_organize || persisted_organize_session;
        let organize_granted = (organize_remembered || organize_session_active) && !paused;
        let any_granted = browse_granted || organize_granted;

        if action == "capabilities" {
            return Ok(ExternalAccessOutcome {
                browse: browse_granted && !private_step,
                organize: organize_granted && !private_step,
                client_key: Some(key),
            });
        }
        let pending = self
            .access
            .pending
            .as_ref()
            .filter(|p| p.key == key && self.pending_target_still_valid(p))
            .and_then(|p| match &self.supervision.active_modal {
                Some(TrustModalState::PairingConsent {
                    decision_id,
                    requested_action,
                    ..
                }) if decision_id == &p.id
                    && self.chrome.overlay == Some(OverlayKind::TrustModal) =>
                {
                    Some((p, requested_action))
                }
                _ => None,
            });
        let pending_scoped: Option<(String, String, TabId)> = if let Some(pc) = self
            .access
            .pending_canvas
            .as_ref()
            .filter(|p| p.client_key == key)
        {
            matches!(
                &self.supervision.active_modal,
                Some(TrustModalState::CanvasViewConsent { decision_id, .. })
                    if decision_id == &pc.decision_id
                        && self.chrome.overlay == Some(OverlayKind::TrustModal)
            )
            .then(|| {
                (
                    pc.decision_id.clone(),
                    "page.canvas_view".to_owned(),
                    pc.tab_id,
                )
            })
        } else if let Some(pf) = self
            .access
            .pending_file
            .as_ref()
            .filter(|p| p.client_key == key)
        {
            matches!(
                &self.supervision.active_modal,
                Some(TrustModalState::FilePickerConsent { decision_id, .. })
                    if decision_id == &pf.decision_id
                        && self.chrome.overlay == Some(OverlayKind::TrustModal)
            )
            .then(|| {
                (
                    pf.decision_id.clone(),
                    "page.choose_file".to_owned(),
                    pf.tab_id,
                )
            })
        } else {
            None
        };
        let requesting = action == "supervision.request_grant";
        let status = || {
            let browse_scope = match (remembered, browse_session_active, env.peer.is_some()) {
                (true, _, _) => "always",
                (_, true, true) => "session",
                (_, true, false) => "connection",
                _ => "none",
            };
            let organize_scope = match (
                organize_remembered,
                organize_session_active,
                env.peer.is_some(),
            ) {
                (true, _, _) => "always",
                (_, true, true) => "session",
                (_, true, false) => "connection",
                _ => "none",
            };
            let scope = if browse_granted {
                browse_scope
            } else if organize_granted {
                organize_scope
            } else {
                "none"
            };
            let any_pending = pending.is_some() || pending_scoped.is_some();
            let pending_decision_id = pending
                .map(|(p, _)| p.id.as_str())
                .or_else(|| pending_scoped.as_ref().map(|(id, _, _)| id.as_str()));
            let pending_action = pending
                .map(|(_, action)| action.as_str())
                .or_else(|| pending_scoped.as_ref().map(|(_, a, _)| a.as_str()));
            let pending_scope = pending.map(|(p, _)| p.grant_scope.as_str());
            let pending_tab = pending
                .map(|(p, _)| p.target_tab.to_string())
                .or_else(|| pending_scoped.as_ref().map(|(_, _, tid)| tid.to_string()));
            let next_step = if private_step {
                "Wait for the owner to finish the private step and resume in Omasium."
            } else if paused {
                "Wait for the owner to choose Hand Back in Omasium."
            } else if pending_scoped.is_some() {
                "Complete or cancel the pending consent dialog in Omasium, then retry with the same client ID."
            } else if pending.is_some() {
                "Choose Approve session or Always allow in Omasium, then retry with the same client ID."
            } else if any_granted {
                "Check the target and refresh the page snapshot before continuing with the same client ID, executable and profile."
            } else {
                "Call supervision.request_grant or retry with --request-approval using the same client ID."
            };
            let state = if private_step {
                "private_step"
            } else if paused {
                "paused"
            } else if any_pending {
                "pending"
            } else if any_granted {
                "ready"
            } else {
                "unapproved"
            };
            serde_json::json!({
                "handoff_state": state,
                "refresh_snapshot": any_granted && !private_step && !any_pending && req.args.get("wait_ms").is_some(),
                "client_id": client_id,
                "window_id": self.controller.window_id().to_string(),
                "profile_id": profile_key,
                "scope": scope,
                "approved": any_granted,
                "remembered": remembered || organize_remembered,
                "browse_approved": browse_granted,
                "browse_scope": browse_scope,
                "organize_approved": organize_granted,
                "organize_scope": organize_scope,
                "organize_remembered": organize_remembered,
                "paused": paused,
                "pending_decision": any_pending,
                "decision_id": pending_decision_id,
                "requested_action": pending_action,
                "requested_scope": pending_scope,
                "target_tab_id": pending_tab,
                "private_step_active": private_step,
                "next_step": next_step,
                "granted_actions": if !private_step {
                    granted_actions_for(browse_granted, organize_granted)
                } else {
                    Vec::new()
                },
                "organize_actions": if organize_granted && !private_step {
                    organize_actions()
                } else {
                    Vec::new()
                },
            })
        };
        if action == "supervision.status" {
            return Err(Box::new(ActionResponse::ok(req, status())));
        }
        let origin_only_read = action == "page.origin"
            || crate::shell::broker_bridge::is_origin_only_wait_request(req);
        if private_step {
            if paused {
                return Err(denied("agent_paused", "The browser owner took over"));
            }
            if origin_only_read && browse_granted {
                let target = req
                    .target
                    .tab_id
                    .as_deref()
                    .or_else(|| req.args.get("tab_id").and_then(|v| v.as_str()));
                if let Some(raw) = target {
                    let valid = raw
                        .parse::<TabId>()
                        .ok()
                        .and_then(|tid| self.controller.tab(tid))
                        .is_some_and(|t| {
                            t.window_id == self.controller.window_id()
                                && !t.is_private
                                && t.profile_id == profile
                        });
                    if !valid {
                        return Err(denied(
                            "wrong_profile",
                            "The selected tab is outside this profile",
                        ));
                    }
                }
                return Ok(ExternalAccessOutcome {
                    browse: true,
                    organize: false,
                    client_key: Some(key),
                });
            }
            return Err(denied(
                "private_step_suspended",
                "Client access is paused during a Private Step",
            ));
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
            return Ok(ExternalAccessOutcome::default());
        }

        // Determine the exact required permission scope (`Browse` vs `Organize`) without ever
        // letting one silently satisfy the other.
        let (required_scope, requested) = if requesting {
            match req.args.get("scope").and_then(|s| s.as_str()) {
                Some("organize" | "organization") => {
                    let act = req
                        .args
                        .get("requested_action")
                        .and_then(|a| a.as_str())
                        .unwrap_or("organization.snapshot");
                    if !eligible_organize(act) {
                        return Err(denied(
                            "owner_only",
                            "This action is outside agent tab and folder organization access",
                        ));
                    }
                    (GrantScope::Organize, act)
                }
                Some("browse") | None => {
                    let act = req
                        .args
                        .get("requested_action")
                        .and_then(|a| a.as_str())
                        .unwrap_or("page.snapshot");
                    if is_organize_only(act) {
                        (GrantScope::Organize, act)
                    } else if eligible(act) {
                        (GrantScope::Browse, act)
                    } else {
                        return Err(denied(
                            "owner_only",
                            "This action is outside agent browsing or organize access",
                        ));
                    }
                }
                Some(other) => {
                    return Err(Box::new(ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "invalid_scope",
                        format!("unknown grant scope '{other}' (expected 'browse' or 'organize')"),
                    )));
                }
            }
        } else if action == "tab.list" {
            if browse_granted || organize_granted {
                (
                    if browse_granted {
                        GrantScope::Browse
                    } else {
                        GrantScope::Organize
                    },
                    action,
                )
            } else {
                (GrantScope::Browse, action)
            }
        } else if is_organize_only(action) {
            (GrantScope::Organize, action)
        } else if eligible(action) {
            (GrantScope::Browse, action)
        } else {
            return Err(denied(
                "owner_only",
                "This action is outside agent browsing or organize access",
            ));
        };

        let has_required_grant = match required_scope {
            GrantScope::Browse => browse_granted,
            GrantScope::Organize => organize_granted,
        };

        let tab = self
            .controller
            .active_tab_id()
            .ok_or_else(|| denied("no_active_tab", "Choose an ordinary tab first"))?;
        let target = req
            .target
            .tab_id
            .as_deref()
            .or_else(|| req.args.get("tab_id").and_then(|v| v.as_str()));
        let selected_tab_id = if let Some(raw) = target {
            let selected = raw
                .parse::<TabId>()
                .ok()
                .and_then(|tid| self.controller.tab(tid))
                .filter(|t| {
                    let same_scope_window = required_scope == GrantScope::Organize
                        || t.window_id == self.controller.window_id();
                    same_scope_window && !t.is_private && t.profile_id == profile
                })
                .ok_or_else(|| {
                    denied("wrong_profile", "The selected tab is outside this profile")
                })?;
            Some(selected.id)
        } else {
            None
        };
        let target_tab_id = selected_tab_id.unwrap_or(tab);
        if !has_required_grant {
            let window_id = self.controller.window_id().to_string();
            let target_tab_str = target_tab_id.to_string();
            let target_active = target_tab_id == tab;
            let grant_details = |handoff_state: &str| {
                serde_json::json!({
                    "status_action": "supervision.status",
                    "client_id": client_id,
                    "window_id": window_id,
                    "can_remember": env.peer.is_some(),
                    "handoff_state": handoff_state,
                    "requested_scope": required_scope.as_str(),
                    "requested_action": requested,
                    "target_tab_id": target_tab_str,
                    "target_active": target_active,
                    "approval_flow": {
                        "action": "supervision.request_grant",
                        "scope": required_scope.as_str(),
                        "requested_action": requested,
                        "target_tab_id": target_tab_str,
                        "retry_flag": "--request-approval",
                    },
                })
            };
            let waiting = |id: String| {
                let msg = match required_scope {
                    GrantScope::Browse => {
                        "Choose Approve session or Always allow in Omasium. Check supervision.status and retry with the same client ID."
                    }
                    GrantScope::Organize => {
                        "Approve 'Organize tabs and folders' (Approve session or Always allow) in Omasium. Check supervision.status and retry with the same client ID."
                    }
                };
                let mut response = ActionResponse::pending_decision(req, id, msg);
                response.target.window_id = Some(window_id.clone());
                response.target.tab_id = Some(target_tab_str.clone());
                if let Some(error) = response.error.as_mut() {
                    error.details = Some(grant_details("pending"));
                }
                Box::new(response)
            };
            if let Some((p, _)) = pending
                && p.grant_scope == required_scope
            {
                return Err(waiting(p.id.clone()));
            }
            if !requesting && req.approval_mode != ApprovalMode::RequestApproval {
                let msg = match required_scope {
                    GrantScope::Browse => {
                        "Call supervision.request_grant for this target tab or retry with --request-approval. Check supervision.status using the same client ID."
                    }
                    GrantScope::Organize => {
                        "Organize tabs and folders requires explicit approval. Call supervision.request_grant with {\"scope\":\"organize\"} or retry with --request-approval. Check supervision.status using the same client ID."
                    }
                };
                let mut response =
                    ActionResponse::err(req, ActionStatus::Denied, "approval_required", msg);
                response.target.window_id = Some(window_id.clone());
                response.target.tab_id = Some(target_tab_str.clone());
                if let Some(error) = response.error.as_mut() {
                    error.details = Some(grant_details("unapproved"));
                }
                return Err(Box::new(response));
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
            let id = self.open_pairing_consent_modal_for_tab(
                Some(target_tab_id),
                client_id.clone(),
                requested.to_owned(),
                reason,
                required_scope,
                window,
                cx,
            );
            self.access.pending = Some(Pending {
                id: id.clone(),
                key,
                profile: profile_key,
                tab,
                target_tab: target_tab_id,
                label: client_id.clone(),
                executable: env.peer.as_ref().map(|p| p.executable.clone()),
                grant_scope: required_scope,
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
        let requires_web_page = is_live_automation_action(action) && !origin_only_read;
        if requires_web_page && let Some(raw) = target {
            self.check_agent_view(raw, req)?;
        }
        if requires_web_page
            && target.is_none()
            && !self.committed_address().starts_with("https://")
            && !self.committed_address().starts_with("http://")
        {
            return Err(denied("internal_page", "Choose a web page"));
        }
        let active_remembered = match required_scope {
            GrantScope::Browse => remembered,
            GrantScope::Organize => organize_remembered,
        };
        self.show_agent_banner(
            &key,
            client_id,
            target_tab_id,
            active_remembered,
            required_scope,
        );
        Ok(ExternalAccessOutcome {
            browse: browse_granted,
            organize: organize_granted,
            client_key: Some(key),
        })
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

    fn show_agent_banner(
        &mut self,
        key: &str,
        label: &str,
        tab: TabId,
        remembered: bool,
        grant_scope: GrantScope,
    ) {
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
        let tab_origin = self
            .controller
            .tab(tab)
            .map(|t| host_from_url(&t.current_url))
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| host_from_url(self.committed_address()));
        let summary = match (grant_scope, remembered) {
            (GrantScope::Organize, true) => "Organize · Always allowed",
            (GrantScope::Organize, false) => "Organize · Session approved",
            (GrantScope::Browse, true) => "Always allowed",
            (GrantScope::Browse, false) => "Session approved",
        };
        self.supervision.upsert_session(ConnectedAgentSession {
            session_id: id,
            client_label: label.into(),
            tab_id: tab,
            origin: tab_origin,
            state: omasium_omarchy::SessionActivityState::Working {
                summary: summary.into(),
            },
            loan_preview: None,
            loan_duration: None,
        });
    }

    fn resolve_scoped_consent_context(
        &self,
        env: &BrokerRequestEnvelope,
        cx: &App,
    ) -> Result<ScopedConsentContext, Box<ActionResponse>> {
        let req = &env.request;
        let denied = |code: &str, why: &str| {
            Box::new(ActionResponse::err(req, ActionStatus::Denied, code, why))
        };
        let is_owner = env.caller.is_owner();
        if !is_owner
            && (self.controller.is_private_workspace_active()
                || self.controller.active_tab().is_some_and(|t| t.is_private))
        {
            return Err(denied(
                "private_window_forbidden",
                "Private browsing and sign-in steps are unavailable",
            ));
        }
        if self.is_private_step_active() {
            return Err(denied(
                "private_step_suspended",
                "Client access is paused during a Private Step",
            ));
        }
        let profile = self.controller.active_profile_id();
        let profile_key = profile.as_ulid().to_string();
        let (client_key, client_label) = match &env.caller {
            CallerIdentity::ExternalClient {
                session_id,
                client_id,
            } => {
                let key = env
                    .peer
                    .as_ref()
                    .map(|p| p.key(client_id, &profile_key))
                    .unwrap_or_else(|| format!("{session_id}/{profile_key}"));
                let paused = cx
                    .try_global::<AccessBook>()
                    .is_some_and(|b| b.0.borrow().paused.contains(&key));
                if paused {
                    return Err(denied("agent_paused", "The browser owner took over"));
                }
                (key, client_id.clone())
            }
            CallerIdentity::Owner { pairing_id, label } => {
                (format!("owner/{pairing_id}/{profile_key}"), label.clone())
            }
            _ => {
                return Err(denied(
                    "owner_only",
                    "This capability requires owner or explicitly consented external client access",
                ));
            }
        };
        let target_raw = req
            .target
            .tab_id
            .as_deref()
            .or_else(|| req.args.get("tab_id").and_then(|v| v.as_str()));
        let tab = match target_raw {
            Some(raw) => raw
                .parse::<TabId>()
                .ok()
                .and_then(|tid| self.controller.tab(tid))
                .filter(|t| {
                    t.window_id == self.controller.window_id()
                        && (is_owner || (!t.is_private && t.profile_id == profile))
                })
                .ok_or_else(|| {
                    denied("wrong_profile", "The selected tab is outside this profile")
                })?,
            None => self
                .controller
                .active_tab()
                .ok_or_else(|| denied("no_active_tab", "Choose an ordinary tab first"))?,
        };
        if tab.is_private {
            return Err(denied(
                "private_window_forbidden",
                "Private tabs are unavailable for canvas views and file picker grants",
            ));
        }
        if !tab.current_url.starts_with("https://") && !tab.current_url.starts_with("http://") {
            return Err(denied("internal_page", "Choose a web page"));
        }
        let Some(view_id) = tab.view_id else {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "tab_not_web_view",
                "Target tab does not have a live web view",
            )));
        };
        let doc_rev = self
            .views
            .get(&view_id)
            .map_or(1, |v| v.document_id().max(1));
        if req
            .target
            .document_id
            .is_some_and(|expected| expected != doc_rev)
        {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "document_changed",
                "Reload the target before continuing",
            )));
        }
        let origin = omasium_automation::redact_url_origin(&tab.current_url);
        Ok(ScopedConsentContext {
            client_key,
            client_label,
            tab_id: tab.id,
            view_id,
            origin,
            doc_rev,
            profile_key,
            is_owner,
        })
    }

    /// Handle `page.canvas_view`: explicitly consented, region-limited, in-memory-only
    /// `<canvas>` frame view (zero disk output, zero recording, auto-revoked on navigation).
    pub(crate) fn handle_canvas_view_broker_request(
        &mut self,
        env: BrokerRequestEnvelope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let req = env.request.clone();
        if req.args.get("path").is_some() {
            let _ = env.reply_tx.send(ActionResponse::err(
                &req,
                ActionStatus::Denied,
                "disk_output_forbidden",
                "page.canvas_view is strictly in-memory with no disk output",
            ));
            return;
        }
        let format = req
            .args
            .get("format")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("png")
            .to_ascii_lowercase();
        if !matches!(format.as_str(), "png" | "jpeg") {
            let _ = env.reply_tx.send(ActionResponse::err(
                &req,
                ActionStatus::Unsupported,
                "invalid_capture",
                "Use format 'png' or 'jpeg'",
            ));
            return;
        }
        let max_width = req
            .args
            .get("max_width")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(CANVAS_VIEW_MAX_WIDTH)
            .clamp(64, CANVAS_VIEW_MAX_WIDTH);
        let max_height = req
            .args
            .get("max_height")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(CANVAS_VIEW_MAX_HEIGHT)
            .clamp(64, CANVAS_VIEW_MAX_HEIGHT);
        let ref_id = req
            .args
            .get("ref")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let selector = req
            .args
            .get("selector")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let reason: String = req
            .args
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect();

        let ScopedConsentContext {
            client_key,
            client_label,
            tab_id,
            view_id,
            origin,
            doc_rev,
            profile_key,
            is_owner,
        } = match self.resolve_scoped_consent_context(&env, cx) {
            Ok(ctx) => ctx,
            Err(resp) => {
                let _ = env.reply_tx.send(*resp);
                return;
            }
        };
        let Some(sender) = self.host.as_ref().map(crate::web::LiveHost::sender) else {
            let _ = env.reply_tx.send(ActionResponse::err(
                &req,
                ActionStatus::Disconnected,
                "cef_host_unavailable",
                "CEF live host is not running",
            ));
            return;
        };
        let bridge = Arc::clone(&self.cdp_bridge);
        let reply_tx = env.reply_tx;
        let request_approval = req.approval_mode == ApprovalMode::RequestApproval;
        let bg = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let probe_res = bg
                .spawn({
                    let bridge = Arc::clone(&bridge);
                    let sender = sender.clone();
                    let ref_id = ref_id.clone();
                    let selector = selector.clone();
                    async move {
                        probe_canvas_region(
                            &bridge,
                            &sender,
                            view_id.raw(),
                            ref_id.as_deref(),
                            selector.as_deref(),
                            max_width,
                            max_height,
                        )
                    }
                })
                .await;

            let probe = match probe_res {
                Ok(p) => p,
                Err(err) => {
                    let _ = reply_tx.send(ActionResponse::err(
                        &req,
                        ActionStatus::Unsupported,
                        "canvas_unavailable",
                        err.to_string(),
                    ));
                    return;
                }
            };

            let decision: Result<CanvasRegionProbe, Box<ActionResponse>> = this
                .update_in(cx, |shell, window, cx| {
                    let valid_now = shell.current_tab_binding(tab_id).is_some_and(|(o, rev)| {
                        o.eq_ignore_ascii_case(&origin) && rev == doc_rev
                    }) && !shell.is_private_step_active();
                    if !valid_now {
                        return Err(Box::new(ActionResponse::err(
                            &req,
                            ActionStatus::StaleTarget,
                            "document_changed",
                            "Tab navigated or changed while preparing canvas view",
                        )));
                    }
                    if is_owner
                        || shell
                            .access
                            .take_matching_canvas_grant(
                                &client_key,
                                tab_id,
                                &origin,
                                doc_rev,
                                &probe,
                                Instant::now(),
                            )
                            .is_some()
                    {
                        return Ok(probe.clone());
                    }

                    let window_id = shell.controller.window_id().to_string();
                    let region_json = serde_json::json!({
                        "x": probe.clip_x,
                        "y": probe.clip_y,
                        "width": probe.clip_width,
                        "height": probe.clip_height,
                    });
                    let waiting = |id: String| {
                        let mut resp = ActionResponse::pending_decision(
                            &req,
                            id,
                            "Allow one-time region-limited canvas view in Omasium, then retry with the same client ID.",
                        );
                        resp.target.window_id = Some(window_id.clone());
                        resp.target.tab_id = Some(tab_id.to_string());
                        if let Some(err) = resp.error.as_mut() {
                            err.details = Some(serde_json::json!({
                                "status_action": "supervision.status",
                                "client_id": client_label,
                                "window_id": window_id,
                                "tab_id": tab_id.to_string(),
                                "origin": origin,
                                "canvas_node_id": probe.canvas_node_id,
                                "region": region_json,
                                "disk_output": false,
                                "recorded": false,
                            }));
                        }
                        Box::new(resp)
                    };
                    if let Some(pc) = &shell.access.pending_canvas
                        && pc.client_key == client_key
                        && pc.tab_id == tab_id
                    {
                        return Err(waiting(pc.decision_id.clone()));
                    }
                    if !request_approval {
                        let mut resp = ActionResponse::err(
                            &req,
                            ActionStatus::Denied,
                            "canvas_consent_required",
                            "Retry page.canvas_view with --request-approval to ask the browser owner for a one-shot, region-limited, in-memory canvas view.",
                        );
                        resp.target.window_id = Some(window_id.clone());
                        resp.target.tab_id = Some(tab_id.to_string());
                        if let Some(err) = resp.error.as_mut() {
                            err.details = Some(serde_json::json!({
                                "status_action": "supervision.status",
                                "client_id": client_label,
                                "window_id": window_id,
                                "tab_id": tab_id.to_string(),
                                "origin": origin,
                                "canvas_node_id": probe.canvas_node_id,
                                "region": region_json,
                                "retry_flag": "--request-approval",
                            }));
                        }
                        return Err(Box::new(resp));
                    }
                    if window.has_active_prompt()
                        || shell.supervision.active_modal.is_some()
                        || shell.chrome.overlay.is_some()
                    {
                        return Err(Box::new(ActionResponse::err(
                            &req,
                            ActionStatus::Denied,
                            "decision_busy",
                            "Finish the current browser dialog first",
                        )));
                    }
                    let id = shell.open_canvas_view_consent_modal(
                        tab_id,
                        client_label.clone(),
                        origin.clone(),
                        probe.canvas_node_id.clone(),
                        probe.clip_width,
                        probe.clip_height,
                        reason.clone(),
                        window,
                        cx,
                    );
                    shell.access.pending_canvas = Some(PendingCanvasConsent {
                        decision_id: id.clone(),
                        client_key: client_key.clone(),
                        profile: profile_key.clone(),
                        tab_id,
                        origin: origin.clone(),
                        document_revision: doc_rev,
                        probe: probe.clone(),
                    });
                    Err(waiting(id))
                })
                .unwrap_or_else(|_| {
                    Err(Box::new(ActionResponse::err(
                        &req,
                        ActionStatus::Disconnected,
                        "shell_disconnected",
                        "Browser window closed before completing canvas view",
                    )))
                });

            let consented_probe = match decision {
                Ok(p) => p,
                Err(resp) => {
                    let _ = reply_tx.send(*resp);
                    return;
                }
            };

            let capture_res = bg
                .spawn(async move {
                    capture_canvas_in_memory(&bridge, &sender, view_id.raw(), &consented_probe, &format)
                })
                .await;
            let final_resp = match capture_res {
                Ok(mut payload) => {
                    payload["tab_id"] = serde_json::json!(tab_id.to_string());
                    payload["origin"] = serde_json::json!(origin);
                    ActionResponse::ok(&req, payload)
                }
                Err(err) => ActionResponse::err(
                    &req,
                    ActionStatus::Unsupported,
                    "canvas_capture_failed",
                    err.to_string(),
                ),
            };
            let _ = reply_tx.send(final_resp);
        })
        .detach();
    }

    /// Handle `page.choose_file`: one-file human OS picker grant strictly bound to
    /// `(client_key, tab_id, origin, document_revision, element_node_id, selected_file)`.
    pub(crate) fn handle_choose_file_broker_request(
        &mut self,
        env: BrokerRequestEnvelope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let req = env.request.clone();
        if req.args.get("path").is_some()
            || req.args.get("paths").is_some()
            || req.args.get("file").is_some()
            || req.args.get("files").is_some()
        {
            let _ = env.reply_tx.send(ActionResponse::err(
                &req,
                ActionStatus::Denied,
                "arbitrary_file_access_forbidden",
                "page.choose_file never accepts client-supplied paths; the browser owner must pick one file in Omasium",
            ));
            return;
        }
        let ref_id = req
            .args
            .get("ref")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let selector = req
            .args
            .get("selector")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let name = req
            .args
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let reason: String = req
            .args
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .take(200)
            .collect();

        let ScopedConsentContext {
            client_key,
            client_label,
            tab_id,
            view_id,
            origin,
            doc_rev,
            profile_key,
            is_owner: _is_owner,
        } = match self.resolve_scoped_consent_context(&env, cx) {
            Ok(ctx) => ctx,
            Err(resp) => {
                let _ = env.reply_tx.send(*resp);
                return;
            }
        };
        let Some(sender) = self.host.as_ref().map(crate::web::LiveHost::sender) else {
            let _ = env.reply_tx.send(ActionResponse::err(
                &req,
                ActionStatus::Disconnected,
                "cef_host_unavailable",
                "CEF live host is not running",
            ));
            return;
        };
        let bridge = Arc::clone(&self.cdp_bridge);
        let reply_tx = env.reply_tx;
        let request_approval = req.approval_mode == ApprovalMode::RequestApproval;
        let bg = cx.background_executor().clone();

        cx.spawn_in(window, async move |this, cx| {
            let probe_res = bg
                .spawn({
                    let bridge = Arc::clone(&bridge);
                    let sender = sender.clone();
                    let ref_id = ref_id.clone();
                    let selector = selector.clone();
                    let name = name.clone();
                    async move {
                        probe_file_input(
                            &bridge,
                            &sender,
                            view_id.raw(),
                            ref_id.as_deref(),
                            selector.as_deref(),
                            name.as_deref(),
                        )
                    }
                })
                .await;

            let probe = match probe_res {
                Ok(p) => p,
                Err(err) => {
                    let _ = reply_tx.send(ActionResponse::err(
                        &req,
                        ActionStatus::Unsupported,
                        "file_input_unavailable",
                        err.to_string(),
                    ));
                    return;
                }
            };

            let decision: Result<SingleFileGrant, Box<ActionResponse>> = this
                .update_in(cx, |shell, window, cx| {
                    let valid_now = shell.current_tab_binding(tab_id).is_some_and(|(o, rev)| {
                        o.eq_ignore_ascii_case(&origin) && rev == doc_rev
                    }) && !shell.is_private_step_active();
                    if !valid_now {
                        return Err(Box::new(ActionResponse::err(
                            &req,
                            ActionStatus::StaleTarget,
                            "document_changed",
                            "Tab navigated or changed while preparing file picker grant",
                        )));
                    }
                    if let Some(grant) = shell.access.take_matching_file_grant(
                        &client_key,
                        tab_id,
                        &origin,
                        doc_rev,
                        &probe.element_node_id,
                        Instant::now(),
                    ) {
                        return Ok(grant);
                    }
                    if !request_approval
                        && shell.access.cancelled_file_pickers.remove(&(
                            client_key.clone(),
                            tab_id,
                            probe.element_node_id.clone(),
                        ))
                    {
                        return Err(Box::new(ActionResponse::err(
                            &req,
                            ActionStatus::Denied,
                            "cancelled_by_user",
                            "File selection was cancelled by the browser owner",
                        )));
                    }

                    let window_id = shell.controller.window_id().to_string();
                    let waiting = |id: String| {
                        let mut resp = ActionResponse::pending_decision(
                            &req,
                            id,
                            "Choose one local file and confirm its size in Omasium, then retry with the same client ID.",
                        );
                        resp.target.window_id = Some(window_id.clone());
                        resp.target.tab_id = Some(tab_id.to_string());
                        if let Some(err) = resp.error.as_mut() {
                            err.details = Some(serde_json::json!({
                                "status_action": "supervision.status",
                                "client_id": client_label,
                                "window_id": window_id,
                                "tab_id": tab_id.to_string(),
                                "origin": origin,
                                "element_node_id": probe.element_node_id,
                                "input_label": probe.input_label,
                                "accept": probe.accept_hint,
                            }));
                        }
                        Box::new(resp)
                    };
                    if let Some(pf) = &shell.access.pending_file
                        && pf.client_key == client_key
                        && pf.tab_id == tab_id
                    {
                        return Err(waiting(pf.decision_id.clone()));
                    }
                    if !request_approval {
                        let mut resp = ActionResponse::err(
                            &req,
                            ActionStatus::Denied,
                            "file_picker_consent_required",
                            "Retry page.choose_file with --request-approval to open Omasium's one-file picker dialog for this target.",
                        );
                        resp.target.window_id = Some(window_id.clone());
                        resp.target.tab_id = Some(tab_id.to_string());
                        if let Some(err) = resp.error.as_mut() {
                            err.details = Some(serde_json::json!({
                                "status_action": "supervision.status",
                                "client_id": client_label,
                                "window_id": window_id,
                                "tab_id": tab_id.to_string(),
                                "origin": origin,
                                "element_node_id": probe.element_node_id,
                                "input_label": probe.input_label,
                                "accept": probe.accept_hint,
                                "retry_flag": "--request-approval",
                            }));
                        }
                        return Err(Box::new(resp));
                    }
                    if window.has_active_prompt()
                        || shell.supervision.active_modal.is_some()
                        || shell.chrome.overlay.is_some()
                    {
                        return Err(Box::new(ActionResponse::err(
                            &req,
                            ActionStatus::Denied,
                            "decision_busy",
                            "Finish the current browser dialog first",
                        )));
                    }
                    let id = shell.open_file_picker_consent_modal(
                        tab_id,
                        client_label.clone(),
                        origin.clone(),
                        probe.element_node_id.clone(),
                        probe.input_label.clone(),
                        probe.accept_hint.clone(),
                        reason.clone(),
                        window,
                        cx,
                    );
                    shell.access.pending_file = Some(PendingFilePickerConsent {
                        decision_id: id.clone(),
                        client_key: client_key.clone(),
                        profile: profile_key.clone(),
                        tab_id,
                        origin: origin.clone(),
                        document_revision: doc_rev,
                        probe: probe.clone(),
                        chosen_file: None,
                    });
                    Err(waiting(id))
                })
                .unwrap_or_else(|_| {
                    Err(Box::new(ActionResponse::err(
                        &req,
                        ActionStatus::Disconnected,
                        "shell_disconnected",
                        "Browser window closed before completing file picker grant",
                    )))
                });

            let grant = match decision {
                Ok(g) => g,
                Err(resp) => {
                    let _ = reply_tx.send(*resp);
                    return;
                }
            };

            let attach_res = bg
                .spawn(async move {
                    attach_single_file_via_cdp(
                        &bridge,
                        &sender,
                        view_id.raw(),
                        &grant.element_node_id,
                        &grant.file,
                    )
                })
                .await;
            let final_resp = match attach_res {
                Ok(mut payload) => {
                    payload["tab_id"] = serde_json::json!(tab_id.to_string());
                    payload["origin"] = serde_json::json!(origin);
                    ActionResponse::ok(&req, payload)
                }
                Err(err) => ActionResponse::err(
                    &req,
                    ActionStatus::Unsupported,
                    "file_attach_failed",
                    err.to_string(),
                ),
            };
            let _ = reply_tx.send(final_resp);
        })
        .detach();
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
            "page.screenshot",
            "page.canvas_view",
            "page.choose_file",
            "supervision.decision_approve",
            "vault.pick",
            "auth.passkey",
            "note.read",
            "workflow.run",
            "window.open_private",
            "sync.export",
        ] {
            assert!(
                !eligible(action),
                "action '{action}' must NOT be in default browsing grant"
            );
        }
    }

    #[test]
    fn canvas_view_and_single_file_grants_enforce_exact_binding_ttl_and_one_shot_use() {
        let mut access = Access::default();
        let tab1 = TabId::from_ulid(omasium_core::Ulid::from_u128(101));
        let tab2 = TabId::from_ulid(omasium_core::Ulid::from_u128(102));
        let now = Instant::now();
        let probe = CanvasRegionProbe {
            canvas_node_id: "n1_7".into(),
            clip_x: 10,
            clip_y: 20,
            clip_width: 800,
            clip_height: 600,
            time_origin_bits: 1234.0f64.to_bits(),
        };
        access.canvas_grants.push(CanvasViewGrant {
            client_key: "client-a".into(),
            tab_id: tab1,
            origin: "https://kvm.example".into(),
            document_revision: 3,
            canvas_node_id: "n1_7".into(),
            clip_x: 10,
            clip_y: 20,
            clip_width: 800,
            clip_height: 600,
            created_at: now,
        });

        // Wrong origin, wrong tab, wrong doc_rev, wrong region, wrong client all fail closed.
        assert!(
            access
                .take_matching_canvas_grant("client-b", tab1, "https://kvm.example", 3, &probe, now)
                .is_none()
        );
        assert!(
            access
                .take_matching_canvas_grant("client-a", tab2, "https://kvm.example", 3, &probe, now)
                .is_none()
        );
        assert!(
            access
                .take_matching_canvas_grant(
                    "client-a",
                    tab1,
                    "https://evil.example",
                    3,
                    &probe,
                    now
                )
                .is_none()
        );
        assert!(
            access
                .take_matching_canvas_grant("client-a", tab1, "https://kvm.example", 4, &probe, now)
                .is_none()
        );
        let shifted = CanvasRegionProbe {
            clip_width: 900,
            ..probe.clone()
        };
        assert!(
            access
                .take_matching_canvas_grant(
                    "client-a",
                    tab1,
                    "https://kvm.example",
                    3,
                    &shifted,
                    now
                )
                .is_none()
        );
        // Exact match succeeds ONCE and is immediately consumed.
        assert!(
            access
                .take_matching_canvas_grant("client-a", tab1, "https://kvm.example", 3, &probe, now)
                .is_some()
        );
        assert!(
            access
                .take_matching_canvas_grant("client-a", tab1, "https://kvm.example", 3, &probe, now)
                .is_none(),
            "canvas grant must be strictly one-shot"
        );

        // Single-file grant enforces exact tab, origin, doc_rev, element, TTL & one-shot use.
        let file = ValidatedLocalFile {
            canonical_path: PathBuf::from("/tmp/mock-installer.iso"),
            file_name: "mock-installer.iso".into(),
            size_bytes: 1_048_576,
        };
        access.file_grants.push(SingleFileGrant {
            client_key: "client-a".into(),
            tab_id: tab1,
            origin: "https://kvm.example".into(),
            document_revision: 5,
            element_node_id: "n1_9".into(),
            file: file.clone(),
            created_at: now,
        });
        assert!(
            access
                .take_matching_file_grant("client-a", tab1, "https://kvm.example", 5, "n1_10", now)
                .is_none()
        );
        assert!(
            access
                .take_matching_file_grant(
                    "client-a",
                    tab1,
                    "https://kvm.example",
                    5,
                    "n1_9",
                    now + Duration::from_secs(61)
                )
                .is_none(),
            "expired file grant must be rejected"
        );
        access.file_grants.push(SingleFileGrant {
            client_key: "client-a".into(),
            tab_id: tab1,
            origin: "https://kvm.example".into(),
            document_revision: 5,
            element_node_id: "n1_9".into(),
            file,
            created_at: now,
        });
        let taken = access
            .take_matching_file_grant("client-a", tab1, "https://kvm.example", 5, "n1_9", now)
            .expect("exact match succeeds once");
        assert_eq!(taken.file.file_name, "mock-installer.iso");
        assert!(
            access
                .take_matching_file_grant("client-a", tab1, "https://kvm.example", 5, "n1_9", now)
                .is_none(),
            "single-file grant must be strictly one-shot"
        );
    }

    #[test]
    fn session_grants_persist_for_24h_expire_cleanly_and_revoke() {
        let mut store = omasium_store::Store::open_in_memory("test").expect("in-memory store");
        let peer = Peer {
            executable: "/usr/bin/omasium-mcp".into(),
            digest: "build1".into(),
        };
        let key = peer.key("bwb-helper", "Main");
        let t0: u64 = 1_770_000_000_000;

        save_sessions_at(&mut store, t0, |map| {
            map.insert(
                key.clone(),
                PersistedSessionGrant {
                    label: "bwb-helper · Main".into(),
                    expires_at_ms: t0 + SESSION_GRANT_TTL_MS,
                },
            );
        })
        .expect("save session grant");

        // Survives restart 2 hours later during a long provisioning wait.
        let two_hours_later = t0 + 2 * 60 * 60 * 1000;
        let loaded = load_sessions(&store, two_hours_later).expect("load session grants");
        assert!(loaded.contains_key(&key));
        assert_eq!(loaded[&key].label, "bwb-helper · Main");

        // Expires strictly after 24 hours.
        let after_24h = t0 + SESSION_GRANT_TTL_MS;
        assert!(
            load_sessions(&store, after_24h)
                .expect("expired check")
                .is_empty()
        );

        // Explicit revocation removes the grant immediately before expiry.
        save_sessions_at(&mut store, two_hours_later, |map| {
            map.remove(&key);
        })
        .expect("revoke session grant");
        assert!(
            load_sessions(&store, two_hours_later)
                .expect("post-revoke check")
                .is_empty()
        );
    }

    #[test]
    fn organize_grants_are_strictly_separate_from_browsing_grants_and_revocable() {
        for action in ORGANIZE_ACTIONS {
            assert!(
                eligible_organize(action),
                "expected '{action}' to be organize-eligible"
            );
        }
        // Browsing grants must NEVER silently include organize-only actions.
        for action in [
            "organization.snapshot",
            "folder.create",
            "folder.rename",
            "folder.move",
            "folder.reorder",
            "folder.toggle",
            "tab.move",
            "tab.reorder",
            "organization.apply",
            "organization.undo",
        ] {
            assert!(
                !eligible(action),
                "browsing grant must NOT include organize action '{action}'"
            );
            assert!(
                is_organize_only(action),
                "'{action}' must be classified as organize-only"
            );
        }
        // Organize grants must NEVER include folder.delete or wider page/private/owner actions.
        for forbidden in [
            "folder.delete",
            "tab.open",
            "tab.close",
            "tab.navigate",
            "page.snapshot",
            "page.click",
            "page.fill",
            "page.read_text",
            "page.eval",
            "note.read",
            "vault.pick",
            "auth.passkey_check",
            "window.open_private",
        ] {
            assert!(
                !eligible_organize(forbidden),
                "organize grant must NOT include '{forbidden}'"
            );
        }

        // Browsing and Organize persisted storage keys are strictly disjoint.
        let mut store = omasium_store::Store::open_in_memory("org-sep").expect("in-memory store");
        let peer = Peer {
            executable: "/usr/bin/omasium-ctl".into(),
            digest: "build1".into(),
        };
        let key = peer.key("organizer-agent", "Main");
        let t0: u64 = 1_780_000_000_000;

        // Saving a browsing session grant does NOT grant organize.
        save_sessions_at(&mut store, t0, |map| {
            map.insert(
                key.clone(),
                PersistedSessionGrant {
                    label: "organizer-agent · Main".into(),
                    expires_at_ms: t0 + SESSION_GRANT_TTL_MS,
                },
            );
        })
        .unwrap();
        assert!(load_sessions(&store, t0).unwrap().contains_key(&key));
        assert!(
            !load_organize_sessions(&store, t0)
                .unwrap()
                .contains_key(&key),
            "browsing session grant must NOT populate organize session grants"
        );
        assert!(
            !load_organize(&store).unwrap().contains_key(&key),
            "browsing grant must NOT populate permanent organize grants"
        );

        // Saving an organize session grant stays isolated from browsing grants, expires after 24h,
        // and clears cleanly on revocation.
        save_sessions_pref_at(&mut store, ORGANIZE_SESSION_PREF, t0, |map| {
            map.insert(
                key.clone(),
                PersistedSessionGrant {
                    label: "organizer-agent · Main".into(),
                    expires_at_ms: t0 + SESSION_GRANT_TTL_MS,
                },
            );
        })
        .unwrap();
        assert!(
            load_organize_sessions(&store, t0 + 1000)
                .unwrap()
                .contains_key(&key)
        );
        assert!(
            load_organize_sessions(&store, t0 + SESSION_GRANT_TTL_MS)
                .unwrap()
                .is_empty(),
            "organize session grant must expire after 24h"
        );
        save_sessions_pref_at(&mut store, ORGANIZE_SESSION_PREF, t0 + 1000, |map| {
            map.remove(&key);
        })
        .unwrap();
        assert!(
            load_organize_sessions(&store, t0 + 1000)
                .unwrap()
                .is_empty(),
            "revoking organize session grant must remove it immediately"
        );
    }
}
