//! Authority-enforced action dispatch wired directly to `omasium-core::BrowserState`
//! and `omasium-engine::Engine`.

use crate::auth::{
    CallerIdentity, ClientHandshake, DecisionOutcome, DecisionStatus, ExternalClientScope,
    GrantToken, LoanScope, LoanToken, OrganizeGrantScope, OwnerScope, PairingToken,
    PendingDecision,
};
use crate::error::BrokerError;
use omasium_core::{
    AttachMode, BatchId, BrowserState, CoreError, DEFAULT_SPLIT_RATIO, FolderId, FolderKind,
    OpenTabOptions, OrgOp, OrgScope, PinId, ProfileId, SplitAxis, SplitOptions, SplitPane, TabId,
    UlidGenerator, WindowId, WorkspaceId,
};
use omasium_engine::{DocumentId, Engine};
use omasium_protocol::{
    ActionCatalog, ActionId, ActionRequest, ActionResponse, ActionSpec, ActionStatus, ApprovalMode,
    AuthorityRequirement, CapabilitiesReport, ConfirmationRule, EventEnvelope, PROTOCOL_VERSION,
    SessionCapabilities, TargetRef,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::str::FromStr;

#[derive(Clone, Debug)]
struct OwnerPairingRecord {
    pairing_id: String,
    label: String,
    token: PairingToken,
    scope: OwnerScope,
    revoked: bool,
}

#[derive(Clone, Debug)]
struct OrganizeGrantRecord {
    grant_id: String,
    label: String,
    token: GrantToken,
    scope: OrganizeGrantScope,
    revoked: bool,
}

#[derive(Clone, Debug)]
struct LoanRecord {
    loan_id: String,
    token: LoanToken,
    scope: LoanScope,
    revoked: bool,
}

#[derive(Clone, Debug)]
struct ExternalSessionRecord {
    scope: ExternalClientScope,
    revoked: bool,
}

/// Central broker state combining `BrowserState`, `Engine`, pairing/grant tables,
/// pending human decisions, Private Step suspension, and event recording.
pub struct BrokerHost<E: Engine> {
    state: BrowserState,
    engine: E,
    catalog: &'static ActionCatalog,
    ulids: UlidGenerator,
    owner_pairings: BTreeMap<String, OwnerPairingRecord>,
    organize_grants: BTreeMap<String, OrganizeGrantRecord>,
    loans: BTreeMap<String, LoanRecord>,
    external_sessions: BTreeMap<String, ExternalSessionRecord>,
    pending_decisions: BTreeMap<String, PendingDecision>,
    private_step_tabs: std::collections::BTreeSet<TabId>,
    global_private_step: bool,
    event_seq: u64,
    events: Vec<EventEnvelope>,
}

impl<E: Engine> BrokerHost<E> {
    /// Construct a new [`BrokerHost`] wrapping `state` and `engine`.
    #[must_use]
    pub fn new(state: BrowserState, engine: E) -> Self {
        Self {
            state,
            engine,
            catalog: ActionCatalog::standard(),
            ulids: UlidGenerator::with_seed(0xB40C_E401),
            owner_pairings: BTreeMap::new(),
            organize_grants: BTreeMap::new(),
            loans: BTreeMap::new(),
            external_sessions: BTreeMap::new(),
            pending_decisions: BTreeMap::new(),
            private_step_tabs: std::collections::BTreeSet::new(),
            global_private_step: false,
            event_seq: 0,
            events: Vec::new(),
        }
    }

    #[must_use]
    pub fn state(&self) -> &BrowserState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut BrowserState {
        &mut self.state
    }

    #[must_use]
    pub fn engine(&self) -> &E {
        &self.engine
    }

    pub fn engine_mut(&mut self) -> &mut E {
        &mut self.engine
    }

    pub fn state_and_engine_mut(&mut self) -> (&mut BrowserState, &mut E) {
        (&mut self.state, &mut self.engine)
    }

    #[must_use]
    pub fn catalog(&self) -> &'static ActionCatalog {
        self.catalog
    }

    #[must_use]
    pub fn emitted_events(&self) -> &[EventEnvelope] {
        &self.events
    }

    fn next_prefixed_id(&mut self, prefix: &str) -> String {
        let ulid = self.ulids.generate(self.state.now_wall_ms());
        format!("{prefix}_{ulid}")
    }

    fn emit_event(
        &mut self,
        event_name: &str,
        request_id: Option<&str>,
        target: TargetRef,
        payload: Value,
    ) -> EventEnvelope {
        self.event_seq += 1;
        let event = EventEnvelope {
            protocol_version: PROTOCOL_VERSION,
            event_id: self.next_prefixed_id("evt"),
            sequence: self.event_seq,
            timestamp_ms: self.state.now_wall_ms(),
            event_name: event_name.to_owned(),
            request_id: request_id.map(str::to_owned),
            target,
            payload,
        };
        self.events.push(event.clone());
        event
    }

    // -------------------------------------------------------------------------
    // Explicit Pairing, Grants, Loans, Private Step & Pending Decisions
    // -------------------------------------------------------------------------

    /// Explicitly pair a local owner controller and issue a cryptographically random [`PairingToken`].
    pub fn issue_owner_pairing(
        &mut self,
        label: impl Into<String>,
        scope: OwnerScope,
    ) -> Result<(String, PairingToken), BrokerError> {
        let pairing_id = self.next_prefixed_id("pair");
        let token = PairingToken::generate()?;
        self.owner_pairings.insert(
            pairing_id.clone(),
            OwnerPairingRecord {
                pairing_id: pairing_id.clone(),
                label: label.into(),
                token: token.clone(),
                scope,
                revoked: false,
            },
        );
        Ok((pairing_id, token))
    }

    /// Revoke an issued owner pairing immediately (invalidates already-connected sessions).
    pub fn revoke_owner_pairing(&mut self, pairing_id: &str) -> bool {
        if let Some(rec) = self.owner_pairings.get_mut(pairing_id) {
            rec.revoked = true;
            true
        } else {
            false
        }
    }

    /// Issue a scoped, revocable [`GrantToken`] for an `OrganizeGrant`.
    pub fn issue_organize_grant(
        &mut self,
        label: impl Into<String>,
        scope: OrganizeGrantScope,
    ) -> Result<(String, GrantToken), BrokerError> {
        let grant_id = self.next_prefixed_id("org");
        let token = GrantToken::generate()?;
        self.organize_grants.insert(
            grant_id.clone(),
            OrganizeGrantRecord {
                grant_id: grant_id.clone(),
                label: label.into(),
                token: token.clone(),
                scope,
                revoked: false,
            },
        );
        Ok((grant_id, token))
    }

    /// Revoke an `OrganizeGrant` immediately.
    pub fn revoke_organize_grant(&mut self, grant_id: &str) -> bool {
        if let Some(rec) = self.organize_grants.get_mut(grant_id) {
            rec.revoked = true;
            true
        } else {
            false
        }
    }

    /// Issue a narrow read-only [`LoanToken`] sharing only chosen text/region.
    pub fn issue_loan(&mut self, scope: LoanScope) -> Result<(String, LoanToken), BrokerError> {
        let loan_id = self.next_prefixed_id("loan");
        let token = LoanToken::generate()?;
        let _ = self
            .state
            .add_tab_loan(scope.tab_id, loan_id.clone(), Some(&mut self.engine));
        self.loans.insert(
            loan_id.clone(),
            LoanRecord {
                loan_id: loan_id.clone(),
                token: token.clone(),
                scope,
                revoked: false,
            },
        );
        Ok((loan_id, token))
    }

    /// Revoke an active [`LoanToken`] immediately and clear the core tab loan lock.
    pub fn revoke_loan(&mut self, loan_id: &str) -> bool {
        if let Some(rec) = self.loans.get_mut(loan_id) {
            rec.revoked = true;
            let _ = self.state.remove_tab_loan(rec.scope.tab_id, loan_id);
            true
        } else {
            false
        }
    }

    /// Grant an explicit action (and optional window/tab scope) to an active `ExternalClient` session.
    pub fn grant_external_action(
        &mut self,
        session_id: &str,
        action: ActionId,
        window_id: Option<WindowId>,
        tab_id: Option<TabId>,
    ) -> bool {
        let Some(sess) = self.external_sessions.get_mut(session_id) else {
            return false;
        };
        sess.scope.allowed_actions.insert(action);
        if let Some(wid) = window_id {
            sess.scope.allowed_windows.insert(wid);
        }
        if let Some(tid) = tab_id {
            sess.scope.allowed_tabs.insert(tid);
        }
        true
    }

    /// Revoke an `ExternalClient` session immediately.
    pub fn revoke_external_session(&mut self, session_id: &str) -> bool {
        if let Some(sess) = self.external_sessions.get_mut(session_id) {
            sess.revoked = true;
            true
        } else {
            false
        }
    }

    /// Suspend external commands/streams during a Private Step (global or per-tab).
    pub fn enter_private_step(&mut self, tab_id: Option<TabId>) {
        match tab_id {
            Some(tid) => {
                self.private_step_tabs.insert(tid);
            }
            None => {
                self.global_private_step = true;
            }
        }
    }

    /// Leave a Private Step once the human explicitly chooses to resume.
    pub fn leave_private_step(&mut self, tab_id: Option<TabId>) {
        match tab_id {
            Some(tid) => {
                self.private_step_tabs.remove(&tid);
            }
            None => {
                self.global_private_step = false;
            }
        }
    }

    /// Inspect all recorded human decisions.
    #[must_use]
    pub fn pending_decisions(&self) -> Vec<&PendingDecision> {
        self.pending_decisions.values().collect()
    }

    /// Look up a specific decision record by ID.
    #[must_use]
    pub fn decision(&self, decision_id: &str) -> Option<&PendingDecision> {
        self.pending_decisions.get(decision_id)
    }

    /// Resolve a pending human decision from trusted browser chrome.
    ///
    /// External callers can NEVER invoke this over IPC; only browser-owned UI calls it.
    pub fn resolve_decision(
        &mut self,
        decision_id: &str,
        outcome: DecisionOutcome,
    ) -> Result<PendingDecision, BrokerError> {
        let (caller_kind, caller_id, grant_action, target) = {
            let dec = self
                .pending_decisions
                .get_mut(decision_id)
                .ok_or_else(|| BrokerError::UnknownDecision(decision_id.to_owned()))?;
            if dec.status != DecisionStatus::Pending {
                return Err(BrokerError::DecisionAlreadyResolved(decision_id.to_owned()));
            }
            dec.status = match outcome {
                DecisionOutcome::Approve => DecisionStatus::Approved,
                DecisionOutcome::Deny => DecisionStatus::Denied,
            };
            (
                dec.caller.kind.clone(),
                dec.caller.id.clone(),
                dec.requested_action
                    .clone()
                    .unwrap_or_else(|| dec.action.clone()),
                dec.target.clone(),
            )
        };

        if outcome == DecisionOutcome::Approve && caller_kind == "external_client" {
            let wid = target
                .window_id
                .as_deref()
                .and_then(|s| WindowId::from_str(s).ok());
            let tid = target
                .tab_id
                .as_deref()
                .and_then(|s| TabId::from_str(s).ok());
            self.grant_external_action(&caller_id, grant_action, wid, tid);
        }

        let resolved = self
            .pending_decisions
            .get(decision_id)
            .cloned()
            .expect("decision exists");
        self.emit_event(
            "decision.resolved",
            None,
            resolved.target.clone(),
            json!({
                "decision_id": resolved.decision_id,
                "status": resolved.status,
            }),
        );
        Ok(resolved)
    }

    /// Authenticate a client handshake and produce a verified [`CallerIdentity`].
    ///
    /// Rejects any fake, empty, unknown, or revoked token with [`BrokerError::AuthDenied`].
    pub fn authenticate(
        &mut self,
        handshake: &ClientHandshake,
    ) -> Result<CallerIdentity, BrokerError> {
        match handshake {
            ClientHandshake::Owner { token } => {
                if token.as_str().is_empty() {
                    return Err(BrokerError::AuthDenied(
                        "owner authentication requires an explicit broker-issued pairing token"
                            .into(),
                    ));
                }
                let matched = self
                    .owner_pairings
                    .values()
                    .find(|rec| !rec.revoked && rec.token.matches(token.as_str()));
                match matched {
                    Some(rec) => Ok(CallerIdentity::Owner {
                        pairing_id: rec.pairing_id.clone(),
                        label: rec.label.clone(),
                    }),
                    None => Err(BrokerError::AuthDenied(
                        "invalid or revoked owner pairing token".into(),
                    )),
                }
            }
            ClientHandshake::OrganizeGrant { token } => {
                let matched = self
                    .organize_grants
                    .values()
                    .find(|rec| !rec.revoked && rec.token.matches(token.as_str()));
                match matched {
                    Some(rec) => Ok(CallerIdentity::OrganizeGrant {
                        grant_id: rec.grant_id.clone(),
                        label: rec.label.clone(),
                    }),
                    None => Err(BrokerError::AuthDenied(
                        "invalid or revoked organize grant token".into(),
                    )),
                }
            }
            ClientHandshake::Loan { token } => {
                let now_ms = self.state.now_wall_ms();
                let matched = self.loans.values().find(|rec| {
                    !rec.revoked
                        && rec.token.matches(token.as_str())
                        && rec.scope.expires_at_ms.is_none_or(|exp| now_ms <= exp)
                });
                match matched {
                    Some(rec) => Ok(CallerIdentity::Loan {
                        loan_id: rec.loan_id.clone(),
                    }),
                    None => Err(BrokerError::AuthDenied(
                        "invalid, expired, or revoked loan token".into(),
                    )),
                }
            }
            ClientHandshake::External { client_id } => {
                let clean = client_id.trim();
                if clean.is_empty() {
                    return Err(BrokerError::AuthDenied(
                        "external client handshake requires a non-empty client_id".into(),
                    ));
                }
                let session_id = self.next_prefixed_id("ext");
                self.external_sessions.insert(
                    session_id.clone(),
                    ExternalSessionRecord {
                        scope: ExternalClientScope::default(),
                        revoked: false,
                    },
                );
                Ok(CallerIdentity::ExternalClient {
                    session_id,
                    client_id: clean.to_owned(),
                })
            }
        }
    }

    // -------------------------------------------------------------------------
    // Main Authority-Enforced Dispatch Entrypoint
    // -------------------------------------------------------------------------

    /// Recheck authority and dispatch a single versioned [`ActionRequest`].
    ///
    /// Guarantees:
    /// - Never opens a human window as a fallback on denial or pending decision.
    /// - Strictly denies `note.*`, `ext.*`, `setup.vault`, `auth.*`, Private windows,
    ///   and unapproved mutations to external clients and `OrganizeGrant`.
    pub fn dispatch(&mut self, caller: &CallerIdentity, req: &ActionRequest) -> ActionResponse {
        // 1. Version check.
        if req.protocol_version != PROTOCOL_VERSION {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "protocol_version_mismatch",
                format!(
                    "unsupported protocol version {} (expected {})",
                    req.protocol_version, PROTOCOL_VERSION
                ),
            );
        }

        // 2. Catalog lookup.
        let Some(spec) = self.catalog.get(&req.action) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "unknown_action",
                format!("unknown action '{}'", req.action),
            );
        };

        // 3. Verify caller credentials are still live & unrevoked on every dispatch.
        if let Err(resp) = self.verify_caller_active(caller, req) {
            return *resp;
        }

        // 4. Discovery actions are callable by any active authenticated caller (scoped).
        if spec.authority == AuthorityRequirement::PublicDiscovery {
            return self.execute_discovery(caller, req);
        }

        // 5. Enforce authority & privacy boundaries BEFORE touching browser state.
        if let Err(resp) = self.enforce_authority(caller, spec, req) {
            return *resp;
        }

        // 6. Verify document/target staleness if explicit document_id was supplied.
        if let Err(resp) = self.check_document_freshness(req) {
            return *resp;
        }

        // 7. Execute wired actions against BrowserState + Engine.
        self.execute_authorized(caller, spec, req)
    }

    fn verify_caller_active(
        &self,
        caller: &CallerIdentity,
        req: &ActionRequest,
    ) -> Result<(), Box<ActionResponse>> {
        match caller {
            CallerIdentity::Owner { pairing_id, .. } => match self.owner_pairings.get(pairing_id) {
                Some(rec) if !rec.revoked => Ok(()),
                _ => Err(Box::new(ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "pairing_revoked",
                    "owner pairing token has been revoked",
                ))),
            },
            CallerIdentity::OrganizeGrant { grant_id, .. } => {
                match self.organize_grants.get(grant_id) {
                    Some(rec) if !rec.revoked => Ok(()),
                    _ => Err(Box::new(ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "grant_revoked",
                        "organize grant has been revoked",
                    ))),
                }
            }
            CallerIdentity::Loan { loan_id } => match self.loans.get(loan_id) {
                Some(rec)
                    if !rec.revoked
                        && rec
                            .scope
                            .expires_at_ms
                            .is_none_or(|exp| self.state.now_wall_ms() <= exp) =>
                {
                    Ok(())
                }
                _ => Err(Box::new(ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "loan_revoked_or_expired",
                    "loan has expired or been revoked",
                ))),
            },
            CallerIdentity::ExternalClient { session_id, .. } => {
                match self.external_sessions.get(session_id) {
                    Some(sess) if !sess.revoked => Ok(()),
                    _ => Err(Box::new(ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "session_revoked",
                        "external client session has been revoked",
                    ))),
                }
            }
        }
    }

    fn enforce_authority(
        &mut self,
        caller: &CallerIdentity,
        spec: &ActionSpec,
        req: &ActionRequest,
    ) -> Result<(), Box<ActionResponse>> {
        let mut referenced_windows = self.collect_referenced_windows(req);
        let referenced_tabs = self.collect_referenced_tabs(req);
        let mut referenced_workspaces = self.collect_referenced_workspaces(req);
        let referenced_folders = self.collect_referenced_folders(req);
        let referenced_pins = self.collect_referenced_pins(req);

        // Expand folder and pin scopes into referenced windows/workspaces so
        // Private-window and OrganizeGrant scope checks cover every indirect target.
        for &fid in &referenced_folders {
            if let Some(folder) = self.state.folder(fid) {
                match folder.scope {
                    OrgScope::Window(wid) => referenced_windows.push(wid),
                    OrgScope::Workspace(ws_id) => referenced_workspaces.push(ws_id),
                }
            }
        }
        for &pid in &referenced_pins {
            if let Some(pin) = self.state.pin(pid) {
                match pin.scope {
                    OrgScope::Window(wid) => referenced_windows.push(wid),
                    OrgScope::Workspace(ws_id) => referenced_workspaces.push(ws_id),
                }
            }
        }

        // Non-owner hard prohibitions: NEVER bypass, NEVER fall back to PendingDecision.
        if !caller.is_owner() {
            // 1. Hard-forbidden action namespaces (`note.*`, `ext.*`, `setup.vault`, `auth.*`, etc.).
            if spec.forbids_external_clients || is_hard_forbidden_for_non_owner(&spec.id) {
                return Err(Box::new(ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "owner_only_action",
                    format!(
                        "action '{}' is strictly owner-only and denied to {}",
                        spec.id,
                        caller.summary().kind
                    ),
                )));
            }

            // 2. Private Step suspension stops outside commands immediately.
            if self.global_private_step
                || referenced_tabs
                    .iter()
                    .any(|tid| self.private_step_tabs.contains(tid))
            {
                return Err(Box::new(ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "private_step_suspended",
                    "external access is suspended during an active Private Step",
                )));
            }

            // 3. Background/external callers never inherit the user's current focus (`docs/cli.md`).
            if req.target.use_focused {
                return Err(Box::new(ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "focused_target_forbidden",
                    "external clients cannot inherit the user's focused window or tab",
                )));
            }

            // 4. Strict Private window / Private tab exclusion.
            for &wid in &referenced_windows {
                if self.state.window(wid).is_some_and(|w| w.is_private()) {
                    return Err(Box::new(ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "private_window_forbidden",
                        "Private windows are strictly inaccessible to external clients and OrganizeGrant",
                    )));
                }
            }
            for &tid in &referenced_tabs {
                if self.state.tab(tid).is_some_and(|t| t.is_private) {
                    return Err(Box::new(ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "private_tab_forbidden",
                        "Private tabs are strictly inaccessible to external clients and OrganizeGrant",
                    )));
                }
            }
        }

        match caller {
            CallerIdentity::Owner { pairing_id, .. } => {
                // Check optional paired window/profile scope.
                let scope = self
                    .owner_pairings
                    .get(pairing_id)
                    .map(|r| r.scope.clone())
                    .unwrap_or_default();
                if let Some(allowed_wins) = &scope.allowed_windows {
                    for &wid in &referenced_windows {
                        if !allowed_wins.contains(&wid) {
                            return Err(Box::new(ActionResponse::err(
                                req,
                                ActionStatus::Denied,
                                "window_outside_owner_pairing_scope",
                                format!(
                                    "window {wid} is outside this owner pairing's allowed scope"
                                ),
                            )));
                        }
                    }
                }
                if let Some(allowed_profs) = &scope.allowed_profiles {
                    for &tid in &referenced_tabs {
                        if let Some(tab) = self.state.tab(tid)
                            && !allowed_profs.contains(&tab.profile_id)
                        {
                            return Err(Box::new(ActionResponse::err(
                                req,
                                ActionStatus::Denied,
                                "profile_outside_owner_pairing_scope",
                                format!(
                                    "tab {tid} profile {} is outside this owner pairing's allowed scope",
                                    tab.profile_id
                                ),
                            )));
                        }
                    }
                }

                // Human-decision-only actions always produce a PendingDecision (never self-approved).
                if spec.human_decision_only {
                    let dec_id = self.queue_pending_decision(
                        caller,
                        req.action.clone(),
                        None,
                        req.target.clone(),
                        format!(
                            "action '{}' requires explicit human confirmation in browser chrome",
                            req.action
                        ),
                    );
                    return Err(Box::new(ActionResponse::pending_decision(
                        req,
                        dec_id,
                        format!(
                            "action '{}' requires human confirmation in browser chrome",
                            req.action
                        ),
                    )));
                }
                Ok(())
            }
            CallerIdentity::Loan { .. } => {
                if !spec.allows_loan {
                    return Err(Box::new(ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "loan_read_only",
                        format!(
                            "Loan caller only permits reading loaned text/region; '{}' is denied",
                            req.action
                        ),
                    )));
                }
                Ok(())
            }
            CallerIdentity::OrganizeGrant { grant_id, .. } => {
                if !spec.allows_organize_grant {
                    return Err(Box::new(ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "outside_organize_grant",
                        format!(
                            "action '{}' is not permitted under an OrganizeGrant",
                            req.action
                        ),
                    )));
                }
                let scope = self
                    .organize_grants
                    .get(grant_id)
                    .map(|r| r.scope.clone())
                    .unwrap_or_default();

                // Enforce scoped workspace / window boundary.
                if (scope.window_id.is_some() || scope.workspace_id.is_some())
                    && req.action.domain_prefix() == "global_pin"
                {
                    return Err(Box::new(ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "out_of_grant_scope",
                        "scoped OrganizeGrant cannot mutate cross-workspace Global Pins",
                    )));
                }
                if let Some(scoped_win) = scope.window_id {
                    for &wid in &referenced_windows {
                        if wid != scoped_win {
                            return Err(Box::new(ActionResponse::err(
                                req,
                                ActionStatus::Denied,
                                "out_of_grant_scope",
                                format!(
                                    "window {wid} is outside OrganizeGrant scope ({scoped_win})"
                                ),
                            )));
                        }
                    }
                    for &tid in &referenced_tabs {
                        if let Some(tab) = self.state.tab(tid)
                            && tab.window_id != scoped_win
                        {
                            return Err(Box::new(ActionResponse::err(
                                req,
                                ActionStatus::Denied,
                                "out_of_grant_scope",
                                format!(
                                    "tab {tid} belongs to window {} outside OrganizeGrant scope ({scoped_win})",
                                    tab.window_id
                                ),
                            )));
                        }
                    }
                }
                if let Some(scoped_ws) = scope.workspace_id {
                    for &ws_id in &referenced_workspaces {
                        if ws_id != scoped_ws {
                            return Err(Box::new(ActionResponse::err(
                                req,
                                ActionStatus::Denied,
                                "out_of_grant_scope",
                                format!(
                                    "workspace {ws_id} is outside OrganizeGrant scope ({scoped_ws})"
                                ),
                            )));
                        }
                    }
                    for &wid in &referenced_windows {
                        if let Some(win) = self.state.window(wid)
                            && win.workspace_id != Some(scoped_ws)
                        {
                            return Err(Box::new(ActionResponse::err(
                                req,
                                ActionStatus::Denied,
                                "out_of_grant_scope",
                                format!(
                                    "window {wid} is not bound to granted workspace {scoped_ws}"
                                ),
                            )));
                        }
                    }
                }
                Ok(())
            }
            CallerIdentity::ExternalClient { session_id, .. } => {
                // Status reads only the authenticated session after the
                // same privacy and target checks as any other session action.
                if req.action.as_str() == "supervision.status" {
                    return Ok(());
                }
                // Explicit grant/loan approval request verbs return PendingDecision (unless requesting forbidden action!).
                if req.action.as_str() == "supervision.request_grant" {
                    let requested_str = req
                        .args
                        .get("requested_action")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let Ok(requested_id) = ActionId::try_new(requested_str) else {
                        return Err(Box::new(ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "invalid_requested_action",
                            "supervision.request_grant requires a valid 'requested_action' ID",
                        )));
                    };
                    let Some(requested_spec) = self.catalog.get(&requested_id) else {
                        return Err(Box::new(ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "unknown_requested_action",
                            format!("unknown requested action '{requested_id}'"),
                        )));
                    };
                    if requested_spec.forbids_external_clients
                        || is_hard_forbidden_for_non_owner(&requested_id)
                    {
                        return Err(Box::new(ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "forbidden_grant_request",
                            format!(
                                "external clients can never be granted owner-only action '{requested_id}'"
                            ),
                        )));
                    }
                    let reason = req
                        .args
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("External client requested action grant")
                        .to_owned();
                    let dec_id = self.queue_pending_decision(
                        caller,
                        req.action.clone(),
                        Some(requested_id),
                        req.target.clone(),
                        reason,
                    );
                    return Err(Box::new(ActionResponse::pending_decision(
                        req,
                        dec_id,
                        "human approval required in browser chrome",
                    )));
                }

                if req.action.as_str() == "supervision.request_loan" {
                    let reason = req
                        .args
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("External client requested text/region loan")
                        .to_owned();
                    let dec_id = self.queue_pending_decision(
                        caller,
                        req.action.clone(),
                        Some(ActionId::new("loan.read")),
                        req.target.clone(),
                        reason,
                    );
                    return Err(Box::new(ActionResponse::pending_decision(
                        req,
                        dec_id,
                        "human approval required to share tab loan",
                    )));
                }

                // Check whether the external session holds an explicit active grant for this action + target.
                let has_grant = self.external_sessions.get(session_id).is_some_and(|sess| {
                    let action_ok = sess.scope.allowed_actions.contains(&req.action);
                    let windows_ok = sess.scope.allowed_windows.is_empty()
                        || referenced_windows
                            .iter()
                            .all(|w| sess.scope.allowed_windows.contains(w));
                    let tabs_ok = sess.scope.allowed_tabs.is_empty()
                        || referenced_tabs
                            .iter()
                            .all(|t| sess.scope.allowed_tabs.contains(t));
                    action_ok && windows_ok && tabs_ok
                });

                if has_grant {
                    return Ok(());
                }

                // If caller explicitly opted into approval flow for a grant-eligible action, queue PendingDecision.
                if req.approval_mode == ApprovalMode::RequestApproval
                    && matches!(
                        spec.confirmation,
                        ConfirmationRule::ExternalApproval
                            | ConfirmationRule::AlwaysHumanConfirmation
                    )
                {
                    let dec_id = self.queue_pending_decision(
                        caller,
                        req.action.clone(),
                        Some(req.action.clone()),
                        req.target.clone(),
                        format!(
                            "external client requested human approval for '{}'",
                            req.action
                        ),
                    );
                    return Err(Box::new(ActionResponse::pending_decision(
                        req,
                        dec_id,
                        format!(
                            "human approval required before external client may execute '{}'",
                            req.action
                        ),
                    )));
                }

                // Default: strictly DENY unapproved mutations without opening any window.
                Err(Box::new(ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "unapproved_mutation",
                    format!(
                        "external client lacks an approved grant for '{}'",
                        req.action
                    ),
                )))
            }
        }
    }

    fn queue_pending_decision(
        &mut self,
        caller: &CallerIdentity,
        action: ActionId,
        requested_action: Option<ActionId>,
        target: TargetRef,
        reason: String,
    ) -> String {
        let decision_id = self.next_prefixed_id("dec");
        let record = PendingDecision {
            decision_id: decision_id.clone(),
            caller: caller.summary(),
            action: action.clone(),
            requested_action,
            target: target.clone(),
            reason: reason.clone(),
            created_at_ms: self.state.now_wall_ms(),
            status: DecisionStatus::Pending,
        };
        self.pending_decisions.insert(decision_id.clone(), record);
        self.emit_event(
            "decision.pending",
            None,
            target,
            json!({
                "decision_id": decision_id,
                "action": action,
                "reason": reason,
            }),
        );
        decision_id
    }

    fn check_document_freshness(&self, req: &ActionRequest) -> Result<(), Box<ActionResponse>> {
        let Some(expected_doc) = req.target.document_id else {
            return Ok(());
        };
        let Some(tab_str) = req.target.tab_id.as_deref() else {
            return Ok(());
        };
        let Ok(tab_id) = TabId::from_str(tab_str) else {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "invalid_tab_id",
                format!("malformed tab_id '{tab_str}'"),
            )));
        };
        let Some(tab) = self.state.tab(tab_id) else {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "tab_not_found",
                format!("tab {tab_id} no longer exists"),
            )));
        };
        if tab.current_document_id != Some(DocumentId::new(expected_doc)) {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "stale_document",
                format!(
                    "tab {tab_id} document changed (expected doc_{expected_doc}, current {:?})",
                    tab.current_document_id
                ),
            )));
        }
        Ok(())
    }

    fn collect_referenced_windows(&self, req: &ActionRequest) -> Vec<WindowId> {
        let mut out = Vec::new();
        for s in [
            req.target.window_id.as_deref(),
            req.args.get("window_id").and_then(Value::as_str),
            req.args.get("target_window_id").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(wid) = WindowId::from_str(s) {
                out.push(wid);
            }
        }
        // Also inspect OrgOp payloads (both externally-tagged enum objects and flat maps).
        if let Some(ops) = req.args.get("ops").and_then(Value::as_array) {
            for op in ops {
                let candidates: Vec<&Value> = match op.as_object() {
                    Some(map) => std::iter::once(op).chain(map.values()).collect(),
                    None => vec![op],
                };
                for val in candidates {
                    if let Some(s) = val.get("window_id").and_then(Value::as_str)
                        && let Ok(wid) = WindowId::from_str(s)
                    {
                        out.push(wid);
                    }
                    if let Some(s) = val
                        .get("scope")
                        .and_then(|sc| sc.get("Window"))
                        .and_then(Value::as_str)
                        && let Ok(wid) = WindowId::from_str(s)
                    {
                        out.push(wid);
                    }
                }
            }
        }
        out
    }

    fn collect_referenced_tabs(&self, req: &ActionRequest) -> Vec<TabId> {
        let mut out = Vec::new();
        for s in [
            req.target.tab_id.as_deref(),
            req.args.get("tab_id").and_then(Value::as_str),
            req.args.get("opener_tab_id").and_then(Value::as_str),
            req.args.get("primary_tab_id").and_then(Value::as_str),
            req.args.get("secondary_tab_id").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(tid) = TabId::from_str(s) {
                out.push(tid);
            }
        }
        if let Some(arr) = req.args.get("tabs").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str()
                    && let Ok(tid) = TabId::from_str(s)
                {
                    out.push(tid);
                }
            }
        }
        if let Some(ops) = req.args.get("ops").and_then(Value::as_array) {
            for op in ops {
                if let Some(obj) = op.as_object() {
                    for val in obj.values() {
                        if let Some(s) = val.get("tab_id").and_then(Value::as_str)
                            && let Ok(tid) = TabId::from_str(s)
                        {
                            out.push(tid);
                        }
                    }
                }
            }
        }
        out
    }

    fn collect_referenced_workspaces(&self, req: &ActionRequest) -> Vec<WorkspaceId> {
        let mut out = Vec::new();
        for s in [
            req.target.workspace_id.as_deref(),
            req.args.get("workspace_id").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(ws_id) = WorkspaceId::from_str(s) {
                out.push(ws_id);
            }
        }
        if let Some(ops) = req.args.get("ops").and_then(Value::as_array) {
            for op in ops {
                if let Some(obj) = op.as_object() {
                    for val in obj.values() {
                        if let Some(s) = val
                            .get("scope")
                            .and_then(|sc| sc.get("Workspace"))
                            .and_then(Value::as_str)
                            && let Ok(ws_id) = WorkspaceId::from_str(s)
                        {
                            out.push(ws_id);
                        }
                    }
                }
            }
        }
        out
    }

    fn collect_referenced_folders(&self, req: &ActionRequest) -> Vec<FolderId> {
        let mut out = Vec::new();
        for s in [
            req.target.folder_id.as_deref(),
            req.args.get("folder_id").and_then(Value::as_str),
            req.args.get("parent_folder_id").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(fid) = FolderId::from_str(s) {
                out.push(fid);
            }
        }
        if let Some(ops) = req.args.get("ops").and_then(Value::as_array) {
            for op in ops {
                if let Some(obj) = op.as_object() {
                    for val in obj.values() {
                        for key in [
                            "folder_id",
                            "parent_folder_id",
                            "new_parent",
                            "target_folder",
                        ] {
                            if let Some(s) = val.get(key).and_then(Value::as_str)
                                && let Ok(fid) = FolderId::from_str(s)
                            {
                                out.push(fid);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    fn collect_referenced_pins(&self, req: &ActionRequest) -> Vec<PinId> {
        let mut out = Vec::new();
        for s in [
            req.target.pin_id.as_deref(),
            req.args.get("pin_id").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        {
            if let Ok(pid) = PinId::from_str(s) {
                out.push(pid);
            }
        }
        if let Some(ops) = req.args.get("ops").and_then(Value::as_array) {
            for op in ops {
                if let Some(obj) = op.as_object() {
                    for val in obj.values() {
                        if let Some(s) = val.get("pin_id").and_then(Value::as_str)
                            && let Ok(pid) = PinId::from_str(s)
                        {
                            out.push(pid);
                        }
                    }
                }
            }
        }
        out
    }

    // -------------------------------------------------------------------------
    // Discovery Execution (`commands`, `describe`, `capabilities`)
    // -------------------------------------------------------------------------

    fn execute_discovery(&self, caller: &CallerIdentity, req: &ActionRequest) -> ActionResponse {
        match req.action.as_str() {
            "commands" => {
                let domain_filter = req.args.get("domain").and_then(Value::as_str);
                let actions: Vec<&ActionSpec> = self
                    .catalog
                    .list()
                    .into_iter()
                    .filter(|spec| match domain_filter {
                        Some(d) => serde_json::to_value(spec.domain)
                            .ok()
                            .and_then(|v| v.as_str().map(|s| s.eq_ignore_ascii_case(d)))
                            .unwrap_or(false),
                        None => true,
                    })
                    .collect();
                ActionResponse::ok(
                    req,
                    json!({
                        "protocol_version": PROTOCOL_VERSION,
                        "count": actions.len(),
                        "actions": actions,
                    }),
                )
            }
            "describe" => {
                let Some(name) = req.args.get("action").and_then(Value::as_str) else {
                    return ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "describe requires string parameter 'action'",
                    );
                };
                match self.catalog.describe(name) {
                    Some(spec) => ActionResponse::ok(req, json!({ "spec": spec })),
                    None => ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "unknown_action",
                        format!("unknown action '{name}'"),
                    ),
                }
            }
            "capabilities" => {
                let session = self.session_capabilities(caller);
                let report = CapabilitiesReport {
                    protocol_version: PROTOCOL_VERSION,
                    engine: self.engine.capabilities(),
                    session,
                };
                ActionResponse::ok(
                    req,
                    serde_json::to_value(report).expect("CapabilitiesReport serializes"),
                )
            }
            _ => ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "unhandled_discovery",
                format!("unhandled discovery action '{}'", req.action),
            ),
        }
    }

    fn session_capabilities(&self, caller: &CallerIdentity) -> SessionCapabilities {
        match caller {
            CallerIdentity::Owner { .. } => SessionCapabilities {
                caller_kind: "owner".to_owned(),
                can_access_private_windows: true,
                can_mutate_organization: true,
                can_mutate_tabs: true,
                can_access_owner_only: true,
                private_step_suspended: false,
                granted_actions: Vec::new(),
            },
            CallerIdentity::OrganizeGrant { .. } => SessionCapabilities {
                caller_kind: "organize_grant".to_owned(),
                can_access_private_windows: false,
                can_mutate_organization: true,
                can_mutate_tabs: false,
                can_access_owner_only: false,
                private_step_suspended: self.global_private_step,
                granted_actions: self
                    .catalog
                    .list()
                    .into_iter()
                    .filter(|s| s.allows_organize_grant)
                    .map(|s| s.id.to_string())
                    .collect(),
            },
            CallerIdentity::ExternalClient { session_id, .. } => {
                let granted: Vec<String> = self
                    .external_sessions
                    .get(session_id)
                    .map(|s| {
                        s.scope
                            .allowed_actions
                            .iter()
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                SessionCapabilities {
                    caller_kind: "external_client".to_owned(),
                    can_access_private_windows: false,
                    can_mutate_organization: false,
                    can_mutate_tabs: !granted.is_empty(),
                    can_access_owner_only: false,
                    private_step_suspended: self.global_private_step,
                    granted_actions: granted,
                }
            }
            CallerIdentity::Loan { .. } => SessionCapabilities {
                caller_kind: "loan".to_owned(),
                can_access_private_windows: false,
                can_mutate_organization: false,
                can_mutate_tabs: false,
                can_access_owner_only: false,
                private_step_suspended: self.global_private_step,
                granted_actions: vec!["loan.read".to_owned()],
            },
        }
    }

    // -------------------------------------------------------------------------
    // Wired Action Execution Against `BrowserState` + `Engine`
    // -------------------------------------------------------------------------

    fn execute_authorized(
        &mut self,
        caller: &CallerIdentity,
        spec: &ActionSpec,
        req: &ActionRequest,
    ) -> ActionResponse {
        match req.action.as_str() {
            // --- Windows ---
            "window.open" => self.exec_window_open(req, false),
            "window.open_private" => self.exec_window_open(req, true),
            "window.list" => self.exec_window_list(caller, req),
            "window.focus" => self.exec_window_focus(req),
            "window.close" => self.exec_window_close(req),
            "rail.toggle" => self.exec_rail_toggle(req),
            "shell.ui_tree" => self.exec_shell_ui_tree(req),

            // --- Tabs ---
            "tab.open" => self.exec_tab_open(caller, req),
            "tab.activate" => self.exec_tab_activate(req),
            "tab.close" => self.exec_tab_close(req),
            "tab.reload" => self.exec_tab_reload(req),
            "tab.navigate" => self.exec_tab_navigate(req),
            "tab.back" => self.exec_tab_history(req, true),
            "tab.forward" => self.exec_tab_history(req, false),
            "tab.list" => self.exec_tab_list(caller, req),
            "tab.reorder" => self.exec_tab_reorder(req),
            "tab.close_children" => self.exec_tab_close_children(req),

            // --- Splits & Detach ---
            "tab.split" => self.exec_tab_split(req),
            "tab.swap_panes" => self.exec_tab_swap_panes(req),
            "tab.flip_split" => self.exec_tab_flip_split(req),
            "tab.unsplit" => self.exec_tab_unsplit(req),
            "tab.focus_pane" => self.exec_tab_focus_pane(req),
            "tab.split_ratio" => self.exec_tab_split_ratio(req),
            "tab.detach" => self.exec_tab_detach(req),
            "tab.attach" => self.exec_tab_attach(req),
            "tab.move" if caller.is_owner() || req.args.get("folder_id").is_some() => {
                self.exec_tab_attach(req)
            }

            // --- Organization ---
            "organization.stash" | "workspace.stash_tabs" => {
                self.exec_organization_stash(caller, req)
            }
            "organization.undo" => self.exec_organization_undo(req),
            "organization.snapshot" => self.exec_organization_snapshot(caller, req),
            "organization.apply" => self.exec_organization_apply(req),
            "folder.create" => self.exec_folder_create(req),
            "folder.rename" => self.exec_folder_rename(req),
            "folder.move" => self.exec_folder_move(req),
            "folder.reorder" => self.exec_folder_reorder(req),
            "folder.toggle" => self.exec_folder_toggle(req),
            "folder.delete" => self.exec_folder_delete(req),
            "folder.reset_pins" => self.exec_folder_reset_pins(req),
            "pin.add" => self.exec_pin_add(req),
            "pin.remove" => self.exec_pin_remove(req),
            "pin.set_home" => self.exec_pin_set_home(req),
            "pin.reset" => self.exec_pin_reset(req),
            "pin.move" => self.exec_pin_move(req),
            "global_pin.add" => self.exec_global_pin_add(req),
            "global_pin.remove" => self.exec_global_pin_remove(req),
            "global_pin.reorder" => self.exec_global_pin_reorder(req),
            "workspace.create" => self.exec_workspace_create(req),
            "workspace.list" => self.exec_workspace_list(req),

            // --- Memory lifecycle ---
            "memory.hibernate" | "tab.hibernate" => self.exec_tab_hibernate(req),
            "memory.wake" | "tab.wake" => self.exec_tab_wake(req),
            "memory.keep_awake" | "tab.keep_awake" => self.exec_tab_keep_awake(req),

            // --- Supervision, loans & Private Step ---
            "supervision.status" => {
                let identity = caller.summary();
                let pending = self
                    .pending_decisions
                    .values()
                    .filter(|d| {
                        d.caller.id == identity.id
                            && d.caller.kind == identity.kind
                            && d.status == DecisionStatus::Pending
                    })
                    .max_by_key(|d| d.created_at_ms);
                let caps = self.session_capabilities(caller);
                let approved = caller.is_owner() || !caps.granted_actions.is_empty();
                ActionResponse::ok(
                    req,
                    json!({
                        "client_id": identity.label,
                        "scope": if approved {"connection"} else {"none"},
                        "approved":approved, "remembered":false, "paused":false,
                        "pending_decision":pending.is_some(),
                        "decision_id":pending.map(|d| &d.decision_id),
                        "requested_action":pending.map(|d| d.requested_action.as_ref().unwrap_or(&d.action)),
                        "granted_actions":caps.granted_actions,
                        "private_step_active":self.global_private_step,
                    }),
                )
            }
            "loan.read" => self.exec_loan_read(caller, req),
            "supervision.private_step_enter" => self.exec_private_step_enter(req),

            // Registered in unified catalog for upcoming phases: honestly report Unsupported.
            _ => ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "action_not_yet_wired",
                format!(
                    "action '{}' (availability: {:?}) is registered in the catalog but not wired in this build",
                    spec.id, spec.availability
                ),
            ),
        }
    }

    fn exec_window_open(&mut self, req: &ActionRequest, private: bool) -> ActionResponse {
        let win_id = if private {
            match self.state.create_private_window() {
                Ok(id) => id,
                Err(e) => return map_core_error(req, e),
            }
        } else {
            let ws_id = match parse_optional_id::<WorkspaceId>(
                req.target
                    .workspace_id
                    .as_deref()
                    .or_else(|| req.args.get("workspace_id").and_then(Value::as_str)),
                "workspace_id",
                req,
            ) {
                Ok(id) => id,
                Err(resp) => return *resp,
            };
            match self.state.create_window(ws_id) {
                Ok(id) => id,
                Err(e) => return map_core_error(req, e),
            }
        };
        let win = self.state.window(win_id).expect("created window exists");
        let payload = json!({
            "window_id": win_id.to_string(),
            "is_private": win.is_private(),
            "workspace_id": win.workspace_id.map(|w| w.to_string()),
            "rail_folded": win.rail_folded,
        });
        let evt = self.emit_event(
            "window.opened",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_window_list(&self, caller: &CallerIdentity, req: &ActionRequest) -> ActionResponse {
        let include_private = caller.is_owner();
        let scoped_window = match caller {
            CallerIdentity::OrganizeGrant { grant_id, .. } => self
                .organize_grants
                .get(grant_id)
                .and_then(|g| g.scope.window_id),
            _ => None,
        };
        let scoped_workspace = match caller {
            CallerIdentity::OrganizeGrant { grant_id, .. } => self
                .organize_grants
                .get(grant_id)
                .and_then(|g| g.scope.workspace_id),
            _ => None,
        };
        let windows: Vec<Value> = self
            .state
            .windows()
            .into_iter()
            .filter(|w| include_private || !w.is_private())
            .filter(|w| scoped_window.is_none_or(|sw| w.id == sw))
            .filter(|w| scoped_workspace.is_none_or(|sws| w.workspace_id == Some(sws)))
            .map(|w| {
                json!({
                    "window_id": w.id.to_string(),
                    "kind": w.kind,
                    "is_private": w.is_private(),
                    "workspace_id": w.workspace_id.map(|ws| ws.to_string()),
                    "rail_folded": w.rail_folded,
                    "focused": self.state.focused_window_id() == Some(w.id),
                    "focused_tab_id": w.focused_tab().map(|t| t.to_string()),
                    "tab_ids": w.tabs.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    "slot": w.slot,
                })
            })
            .collect();
        ActionResponse::ok(req, json!({ "windows": windows }))
    }

    fn exec_window_focus(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, false) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        if let Err(e) = self.state.focus_window(win_id, &mut self.engine) {
            return map_core_error(req, e);
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        let payload = json!({ "window_id": win_id.to_string() });
        let evt = self.emit_event(
            "window.focused",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_window_close(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, false) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        if let Err(e) = self.state.close_window(win_id, &mut self.engine) {
            return map_core_error(req, e);
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        let payload = json!({ "closed_window_id": win_id.to_string() });
        let evt = self.emit_event(
            "window.closed",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_rail_toggle(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, true) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(current) = self.state.window(win_id).map(|w| w.rail_folded) else {
            return ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "unknown_window",
                format!("window {win_id} does not exist"),
            );
        };
        let next = req
            .args
            .get("folded")
            .and_then(Value::as_bool)
            .unwrap_or(!current);
        if let Err(e) = self.state.set_window_rail_folded(win_id, next) {
            return map_core_error(req, e);
        }
        let payload = json!({ "window_id": win_id.to_string(), "rail_folded": next });
        let evt = self.emit_event(
            "rail.toggled",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_shell_ui_tree(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, true) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(window) = self.state.window(win_id) else {
            return ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "unknown_window",
                format!("window {win_id} does not exist"),
            );
        };
        let include_tabs = req
            .args
            .get("include_tabs")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let workspace_name = window
            .workspace_id
            .and_then(|ws_id| self.state.workspace(ws_id))
            .map(|ws| ws.name.clone())
            .unwrap_or_else(|| "default".to_owned());
        let workspace_id_str = window
            .workspace_id
            .map(|id| id.to_string())
            .unwrap_or_default();
        let is_private_ws = window.is_private();
        let rail_open = !window.rail_folded;
        let rail_width = if rail_open { 232.0 } else { 0.0 };
        let win_w = 1160.0_f64;
        let win_h = 720.0_f64;
        let top_h = 30.0_f64;
        let tab_ids = window.tabs.clone();
        let active_tab_id = window.focused_tab();
        let split_active = matches!(window.slot, Some(omasium_core::ContentSlot::Split { .. }));

        let mut tab_rows = Vec::new();
        let mut rail_tab_nodes = Vec::new();
        for tid in &tab_ids {
            if let Some(tab) = self.state.tab(*tid) {
                let is_active = Some(*tid) == active_tab_id;
                let origin = tab
                    .current_url
                    .split('/')
                    .take(3)
                    .collect::<Vec<_>>()
                    .join("/");
                if include_tabs {
                    tab_rows.push(json!({
                        "tab_id": tid.to_string(),
                        "title": tab.title,
                        "url": tab.current_url,
                        "origin": origin,
                        "active": is_active,
                        "pinned": tab.pin_id.is_some(),
                        "loading": false,
                        "reader_mode": false,
                        "is_private": tab.is_private,
                        "muted": false,
                        "audible": tab.lifecycle.audible,
                        "split_pane": Value::Null,
                        "agent_controlled": false,
                        "agent_label": Value::Null,
                    }));
                }
                rail_tab_nodes.push(json!({
                    "id": format!("rail-tab-{tid}"),
                    "role": "tab",
                    "label": tab.title,
                    "bounds": Value::Null,
                    "focused": false,
                    "selected": is_active,
                    "checked": Value::Null,
                    "expanded": Value::Null,
                    "disabled": false,
                    "value": tab.current_url,
                    "children": [],
                }));
            }
        }

        let mut root_children = vec![json!({
            "id": "topbar",
            "role": "toolbar",
            "label": "Top Chrome Bar",
            "bounds": { "x": 0.0, "y": 0.0, "width": win_w, "height": top_h },
            "focused": false,
            "selected": false,
            "checked": Value::Null,
            "expanded": Value::Null,
            "disabled": false,
            "value": Value::Null,
            "children": [
                {
                    "id": "topbar-rail-toggle",
                    "role": "button",
                    "label": "Toggle Left Rail",
                    "bounds": { "x": 6.0, "y": 4.0, "width": 24.0, "height": 22.0 },
                    "focused": false,
                    "selected": rail_open,
                    "checked": rail_open,
                    "expanded": rail_open,
                    "disabled": false,
                    "value": Value::Null,
                    "children": []
                },
                {
                    "id": "topbar-address",
                    "role": "textbox",
                    "label": "Address Bar",
                    "bounds": Value::Null,
                    "focused": false,
                    "selected": false,
                    "checked": Value::Null,
                    "expanded": Value::Null,
                    "disabled": false,
                    "value": active_tab_id
                        .and_then(|id| self.state.tab(id))
                        .map(|t| t.current_url.clone()),
                    "children": []
                }
            ]
        })];
        if rail_open {
            root_children.push(json!({
                "id": "left-rail",
                "role": "navigation",
                "label": format!("Workspace · {workspace_name}"),
                "bounds": { "x": 0.0, "y": top_h, "width": rail_width, "height": win_h - top_h },
                "focused": false,
                "selected": false,
                "checked": Value::Null,
                "expanded": true,
                "disabled": false,
                "value": workspace_name,
                "children": rail_tab_nodes,
            }));
        }
        root_children.push(json!({
            "id": "page-viewport",
            "role": "region",
            "label": "Page Viewport",
            "bounds": { "x": rail_width, "y": top_h, "width": win_w - rail_width, "height": win_h - top_h },
            "focused": true,
            "selected": false,
            "checked": Value::Null,
            "expanded": Value::Null,
            "disabled": false,
            "value": active_tab_id.map(|id| id.to_string()),
            "children": [],
        }));

        let payload = json!({
            "schema_version": 1,
            "source": "broker_state",
            "window": {
                "window_id": win_id.to_string(),
                "window_mode": "browser",
                "app_id": "omasium",
                "workspace_id": workspace_id_str,
                "workspace_name": workspace_name,
                "is_private_workspace": is_private_ws,
                "width": win_w,
                "height": win_h,
                "scale_factor": 1.0,
                "focus_region": "page",
                "active_tab_id": active_tab_id.map(|id| id.to_string()),
                "tab_count": tab_ids.len(),
                "split_active": split_active,
            },
            "layout": {
                "top_bar": { "x": 0.0, "y": 0.0, "width": win_w, "height": top_h },
                "left_rail": if rail_open {
                    json!({ "x": 0.0, "y": top_h, "width": rail_width, "height": win_h - top_h })
                } else {
                    Value::Null
                },
                "left_rail_presentation": if rail_open { "docked" } else { "closed" },
                "page_bounds": { "x": rail_width, "y": top_h, "width": win_w - rail_width, "height": win_h - top_h },
                "right_panel": Value::Null,
                "right_panel_presentation": "closed",
                "right_panel_tab": Value::Null,
                "ultra_narrow": false,
            },
            "overlays": {
                "active_overlay": Value::Null,
                "find_bar_open": false,
                "devtools_open": false,
                "passkey_modal": false,
                "vault_picker": false,
                "permission_prompts": 0,
                "before_unload_prompt": false,
                "private_step_active": self.global_private_step,
                "context_menu_open": false,
                "toast": Value::Null,
            },
            "tabs": tab_rows,
            "root": {
                "id": "window-root",
                "role": "window",
                "label": format!("Omasium · {workspace_name}"),
                "bounds": { "x": 0.0, "y": 0.0, "width": win_w, "height": win_h },
                "focused": true,
                "selected": false,
                "checked": Value::Null,
                "expanded": Value::Null,
                "disabled": false,
                "value": Value::Null,
                "children": root_children,
            }
        });
        ActionResponse::ok(req, payload)
    }

    fn exec_tab_open(&mut self, caller: &CallerIdentity, req: &ActionRequest) -> ActionResponse {
        let allow_focused = caller.is_owner();
        let win_id = match resolve_window_id(&self.state, req, allow_focused) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(url) = req.args.get("url").and_then(Value::as_str) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "tab.open requires string parameter 'url'",
            );
        };
        let background = req
            .args
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let activate = req
            .args
            .get("activate")
            .and_then(Value::as_bool)
            .unwrap_or(!background);
        let cold = req
            .args
            .get("cold")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let title = req
            .args
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let opener_tab_id = match parse_optional_id::<TabId>(
            req.args.get("opener_tab_id").and_then(Value::as_str),
            "opener_tab_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let profile_override = match parse_optional_id::<ProfileId>(
            req.target
                .profile_id
                .as_deref()
                .or_else(|| req.args.get("profile_id").and_then(Value::as_str)),
            "profile_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };

        let tab_id = match self.state.open_tab(
            win_id,
            url,
            OpenTabOptions {
                opener_tab_id,
                profile_override,
                activate,
                title,
                cold,
            },
            &mut self.engine,
        ) {
            Ok(id) => id,
            Err(e) => return map_core_error(req, e),
        };
        let _ = self.state.process_engine_events(&mut self.engine);
        let tab = self.state.tab(tab_id).expect("opened tab exists");
        let payload = json!({
            "tab_id": tab.id.to_string(),
            "window_id": tab.window_id.to_string(),
            "profile_id": tab.profile_id.to_string(),
            "url": tab.current_url,
            "title": tab.title,
            "document_id": tab.current_document_id.map(DocumentId::raw),
            "tier": tab.tier(),
        });
        let evt = self.emit_event(
            "tab.opened",
            Some(&req.request_id),
            TargetRef::tab(tab.id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_activate(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        if let Err(e) = self.state.activate_tab(tab_id, &mut self.engine) {
            return map_core_error(req, e);
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        let tab = self.state.tab(tab_id).expect("activated tab exists");
        let payload = json!({
            "tab_id": tab.id.to_string(),
            "window_id": tab.window_id.to_string(),
            "document_id": tab.current_document_id.map(DocumentId::raw),
            "tier": tab.tier(),
        });
        let evt = self.emit_event(
            "tab.activated",
            Some(&req.request_id),
            TargetRef::tab(tab.id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_close(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let next_focus = match self.state.close_tab(tab_id, &mut self.engine) {
            Ok(next) => next,
            Err(e) => return map_core_error(req, e),
        };
        let _ = self.state.process_engine_events(&mut self.engine);
        let payload = json!({
            "closed_tab_id": tab_id.to_string(),
            "next_focused_tab_id": next_focus.map(|t| t.to_string()),
        });
        let evt = self.emit_event(
            "tab.closed",
            Some(&req.request_id),
            TargetRef::tab(tab_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_reload(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        if let Err(e) = self.state.reload_tab(tab_id, &mut self.engine) {
            return map_core_error(req, e);
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        let tab = self.state.tab(tab_id).expect("reloaded tab exists");
        let payload = json!({
            "tab_id": tab.id.to_string(),
            "document_id": tab.current_document_id.map(DocumentId::raw),
            "url": tab.current_url,
        });
        let evt = self.emit_event(
            "tab.reloaded",
            Some(&req.request_id),
            TargetRef::tab(tab.id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_navigate(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(url) = req.args.get("url").and_then(Value::as_str) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "tab.navigate requires string parameter 'url'",
            );
        };
        if let Err(e) = self.state.navigate_tab(tab_id, url, &mut self.engine) {
            return map_core_error(req, e);
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        let tab = self.state.tab(tab_id).expect("navigated tab exists");
        let payload = json!({
            "tab_id": tab.id.to_string(),
            "url": tab.current_url,
            "title": tab.title,
            "document_id": tab.current_document_id.map(DocumentId::raw),
        });
        let evt = self.emit_event(
            "tab.navigated",
            Some(&req.request_id),
            TargetRef::tab(tab.id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_history(&mut self, req: &ActionRequest, back: bool) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let res = if back {
            self.state.go_back(tab_id, &mut self.engine)
        } else {
            self.state.go_forward(tab_id, &mut self.engine)
        };
        if let Err(e) = res {
            return map_core_error(req, e);
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        let tab = self.state.tab(tab_id).expect("tab exists");
        ActionResponse::ok(
            req,
            json!({
                "tab_id": tab.id.to_string(),
                "url": tab.current_url,
                "document_id": tab.current_document_id.map(DocumentId::raw),
            }),
        )
    }

    fn exec_tab_list(&self, caller: &CallerIdentity, req: &ActionRequest) -> ActionResponse {
        let include_private = caller.is_owner();
        let filter_win = req
            .target
            .window_id
            .as_deref()
            .or_else(|| req.args.get("window_id").and_then(Value::as_str))
            .and_then(|s| WindowId::from_str(s).ok());
        let scoped_win = match caller {
            CallerIdentity::OrganizeGrant { grant_id, .. } => self
                .organize_grants
                .get(grant_id)
                .and_then(|g| g.scope.window_id),
            _ => None,
        };
        let tabs: Vec<Value> = self
            .state
            .windows()
            .into_iter()
            .filter(|w| include_private || !w.is_private())
            .filter(|w| filter_win.is_none_or(|fw| w.id == fw))
            .filter(|w| scoped_win.is_none_or(|sw| w.id == sw))
            .flat_map(|w| {
                let ws_name = if w.is_private() {
                    "Private".to_owned()
                } else if let Some(ws_id) = w.workspace_id {
                    self.state
                        .workspace(ws_id)
                        .map(|ws| ws.name.clone())
                        .unwrap_or_else(|| "Main".to_owned())
                } else {
                    "Main".to_owned()
                };
                w.tabs
                    .iter()
                    .filter_map(move |tid| self.state.tab(*tid).map(|t| (w, ws_name.clone(), t)))
            })
            .map(|(w, ws_name, t)| {
                let folder_id = self.state.effective_tab_folder(t.id);
                json!({
                    "tab_id": t.id.to_string(),
                    "window_id": t.window_id.to_string(),
                    "workspace_id": w.workspace_id.map(|ws| ws.to_string()),
                    "workspace_name": ws_name,
                    "folder_id": folder_id.map(|f| f.to_string()),
                    "pin_id": t.pin_id.map(|p| p.to_string()),
                    "profile_id": t.profile_id.to_string(),
                    "title": t.title,
                    "url": t.current_url,
                    "tier": t.tier(),
                    "is_pinned": t.is_pinned(),
                    "split_pair_id": t.split_pair_id.map(|p| p.to_string()),
                })
            })
            .collect();
        ActionResponse::ok(req, json!({ "tabs": tabs }))
    }

    fn exec_tab_reorder(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(win_id) = self.state.tab(tab_id).map(|t| t.window_id) else {
            return ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "unknown_tab",
                format!("tab {tab_id} does not exist"),
            );
        };
        let Some(index) = req.args.get("index").and_then(Value::as_u64) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "tab.reorder requires integer parameter 'index'",
            );
        };
        if let Err(e) = self.state.reorder_tab(win_id, tab_id, index as usize) {
            return map_core_error(req, e);
        }
        ActionResponse::ok(
            req,
            json!({
                "tab_id": tab_id.to_string(),
                "window_id": win_id.to_string(),
                "index": self.state.window(win_id).and_then(|w| w.tab_index(tab_id)),
            }),
        )
    }

    fn exec_tab_close_children(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let closed = match self.state.close_child_tabs(tab_id, &mut self.engine) {
            Ok(ids) => ids,
            Err(e) => return map_core_error(req, e),
        };
        let _ = self.state.process_engine_events(&mut self.engine);
        ActionResponse::ok(
            req,
            json!({
                "closed_tabs": closed.into_iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            }),
        )
    }

    fn exec_tab_split(&mut self, req: &ActionRequest) -> ActionResponse {
        let (primary, secondary) = if let Some(arr) = req.args.get("tabs").and_then(Value::as_array)
            && arr.len() == 2
        {
            let p = arr[0].as_str().and_then(|s| TabId::from_str(s).ok());
            let s = arr[1].as_str().and_then(|s| TabId::from_str(s).ok());
            match (p, s) {
                (Some(p), Some(s)) => (p, s),
                _ => {
                    return ActionResponse::err(
                        req,
                        ActionStatus::StaleTarget,
                        "invalid_tab_id",
                        "tab.split 'tabs' array must contain two valid TabId strings",
                    );
                }
            }
        } else {
            let p_str = req.args.get("primary_tab_id").and_then(Value::as_str);
            let s_str = req.args.get("secondary_tab_id").and_then(Value::as_str);
            match (
                p_str.and_then(|s| TabId::from_str(s).ok()),
                s_str.and_then(|s| TabId::from_str(s).ok()),
            ) {
                (Some(p), Some(s)) => (p, s),
                _ => {
                    return ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "tab.split requires 'primary_tab_id' & 'secondary_tab_id' (or 2-element 'tabs')",
                    );
                }
            }
        };

        let win_id = match parse_optional_id::<WindowId>(
            req.target
                .window_id
                .as_deref()
                .or_else(|| req.args.get("window_id").and_then(Value::as_str)),
            "window_id",
            req,
        ) {
            Ok(Some(wid)) => wid,
            Ok(None) => match self.state.tab(primary) {
                Some(t) => t.window_id,
                None => {
                    return ActionResponse::err(
                        req,
                        ActionStatus::StaleTarget,
                        "unknown_tab",
                        format!("tab {primary} does not exist"),
                    );
                }
            },
            Err(resp) => return *resp,
        };

        let axis = match req.args.get("axis").and_then(Value::as_str) {
            Some("vertical") => SplitAxis::Vertical,
            _ => SplitAxis::Horizontal,
        };
        let ratio = req
            .args
            .get("ratio")
            .and_then(Value::as_f64)
            .map_or(DEFAULT_SPLIT_RATIO, |r| r as f32);
        let focused = match req.args.get("focused").and_then(Value::as_str) {
            Some("primary") => SplitPane::Primary,
            _ => SplitPane::Secondary,
        };

        let pair_id = match self.state.split_tabs(
            win_id,
            primary,
            secondary,
            SplitOptions {
                axis,
                ratio,
                focused,
            },
            &mut self.engine,
        ) {
            Ok(id) => id,
            Err(e) => return map_core_error(req, e),
        };
        let _ = self.state.process_engine_events(&mut self.engine);
        let pair = self
            .state
            .split_pair(pair_id)
            .expect("created split exists");
        let payload = json!({
            "pair_id": pair.pair_id.to_string(),
            "window_id": pair.window_id.to_string(),
            "axis": pair.axis,
            "ratio": pair.ratio,
            "primary": pair.primary.to_string(),
            "secondary": pair.secondary.to_string(),
            "focused": pair.last_focused,
        });
        let evt = self.emit_event(
            "split.created",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_swap_panes(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, false) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        if let Err(e) = self.state.swap_split_panes(win_id) {
            return map_core_error(req, e);
        }
        let slot = self.state.window(win_id).and_then(|w| w.slot);
        let payload = json!({ "window_id": win_id.to_string(), "slot": slot });
        let evt = self.emit_event(
            "split.swapped",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_flip_split(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, false) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let axis = match self.state.flip_split_axis(win_id) {
            Ok(a) => a,
            Err(e) => return map_core_error(req, e),
        };
        let payload = json!({ "window_id": win_id.to_string(), "axis": axis });
        let evt = self.emit_event(
            "split.flipped",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_unsplit(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, false) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let focused = match self.state.unsplit(win_id, &mut self.engine) {
            Ok(tid) => tid,
            Err(e) => return map_core_error(req, e),
        };
        let _ = self.state.process_engine_events(&mut self.engine);
        let payload = json!({
            "window_id": win_id.to_string(),
            "focused_tab_id": focused.to_string(),
        });
        let evt = self.emit_event(
            "split.dissolved",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_focus_pane(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, false) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let pane = match req.args.get("pane").and_then(Value::as_str) {
            Some("primary") => SplitPane::Primary,
            Some("secondary") => SplitPane::Secondary,
            _ => {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "missing_parameter",
                    "tab.focus_pane requires 'pane' ('primary' or 'secondary')",
                );
            }
        };
        let focused = match self.state.focus_split_pane(win_id, pane, &mut self.engine) {
            Ok(tid) => tid,
            Err(e) => return map_core_error(req, e),
        };
        let _ = self.state.process_engine_events(&mut self.engine);
        ActionResponse::ok(
            req,
            json!({
                "window_id": win_id.to_string(),
                "focused_tab_id": focused.to_string(),
                "pane": pane,
            }),
        )
    }

    fn exec_tab_split_ratio(&mut self, req: &ActionRequest) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, false) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let res = match req.args.get("ratio").and_then(Value::as_f64) {
            Some(r) => self.state.set_split_ratio(win_id, r as f32),
            None => self.state.reset_split_ratio(win_id),
        };
        match res {
            Ok(clamped) => ActionResponse::ok(
                req,
                json!({ "window_id": win_id.to_string(), "ratio": clamped }),
            ),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_tab_detach(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let fold_rail = req.args.get("fold_rail").and_then(Value::as_bool);
        let new_win_id = match self.state.detach_tab(tab_id, fold_rail, &mut self.engine) {
            Ok(id) => id,
            Err(e) => return map_core_error(req, e),
        };
        let _ = self.state.process_engine_events(&mut self.engine);
        let win = self
            .state
            .window(new_win_id)
            .expect("detached window exists");
        let payload = json!({
            "window_id": new_win_id.to_string(),
            "tab_id": tab_id.to_string(),
            "rail_folded": win.rail_folded,
        });
        let evt = self.emit_event(
            "tab.detached",
            Some(&req.request_id),
            TargetRef::tab(tab_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_tab_attach(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let moving = req.action.as_str() == "tab.move";
        let folder = req.args.get("folder_id");
        let destination = req.args.get("window_id");
        if (folder.is_some() || destination.is_some())
            && let Some(source) = &req.target.window_id
            && self
                .state
                .tab(tab_id)
                .is_none_or(|t| t.window_id.to_string() != *source)
        {
            return ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "window_unavailable",
                "Tab changed windows",
            );
        }
        if let Some(value) = folder {
            if !moving || destination.is_some() {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_destination",
                    "Choose one destination",
                );
            }
            let target_folder = if value.is_null() {
                None
            } else {
                let Some(id) = value.as_str().and_then(|id| id.parse::<FolderId>().ok()) else {
                    return ActionResponse::err(
                        req,
                        ActionStatus::StaleTarget,
                        "invalid_folder_id",
                        "Invalid destination folder",
                    );
                };
                Some(id)
            };
            if let Err(e) = self.state.move_tab_to_folder(tab_id, target_folder) {
                return map_core_error(req, e);
            }
            return ActionResponse::ok(
                req,
                json!({
                    "tab_id": tab_id.to_string(),
                    "folder_id": target_folder.map(|id| id.to_string()),
                    "moved": true,
                }),
            );
        }
        let target_win_id = if let Some(value) = destination {
            let Some(id) = value.as_str().and_then(|id| id.parse::<WindowId>().ok()) else {
                return ActionResponse::err(
                    req,
                    ActionStatus::StaleTarget,
                    "invalid_window_id",
                    "Invalid destination window",
                );
            };
            id
        } else {
            // Compatibility for pre-0.4.1 callers that supplied only target.window_id.
            match resolve_window_id(&self.state, req, false) {
                Ok(id) => id,
                Err(resp) => return *resp,
            }
        };
        let mode = match req.args.get("mode").and_then(Value::as_str) {
            Some("split") => {
                let axis = match req.args.get("axis").and_then(Value::as_str) {
                    Some("vertical") => SplitAxis::Vertical,
                    _ => SplitAxis::Horizontal,
                };
                let ratio = req
                    .args
                    .get("ratio")
                    .and_then(Value::as_f64)
                    .map_or(DEFAULT_SPLIT_RATIO, |r| r as f32);
                AttachMode::AsSplit { axis, ratio }
            }
            _ => AttachMode::AsTab,
        };
        if let Err(e) = self
            .state
            .attach_tab(tab_id, target_win_id, mode, &mut self.engine)
        {
            return map_core_error(req, e);
        }
        let _ = self.state.process_engine_events(&mut self.engine);
        let payload = json!({
            "tab_id": tab_id.to_string(),
            "window_id": target_win_id.to_string(),
        });
        let evt = self.emit_event(
            if moving { "tab.moved" } else { "tab.attached" },
            Some(&req.request_id),
            TargetRef::tab(tab_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_organization_stash(
        &mut self,
        caller: &CallerIdentity,
        req: &ActionRequest,
    ) -> ActionResponse {
        let win_id = match resolve_window_id(&self.state, req, caller.is_owner()) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let label = req
            .args
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let outcome = match self
            .state
            .quick_stash(win_id, label, Some(&mut self.engine))
        {
            Ok(o) => o,
            Err(e) => return map_core_error(req, e),
        };
        let _ = self.state.process_engine_events(&mut self.engine);
        let payload = json!({
            "batch_id": outcome.batch_id.to_string(),
            "folder_id": outcome.folder_id.to_string(),
            "stashed_tabs": outcome.stashed_tabs.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "skipped_protected": outcome.skipped_protected.iter().map(|(tid, reasons)| {
                json!({ "tab_id": tid.to_string(), "reasons": reasons })
            }).collect::<Vec<_>>(),
        });
        let evt = self.emit_event(
            "organization.stashed",
            Some(&req.request_id),
            TargetRef::window(win_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_organization_undo(&mut self, req: &ActionRequest) -> ActionResponse {
        let batch_opt = match parse_optional_id::<BatchId>(
            req.target
                .batch_id
                .as_deref()
                .or_else(|| req.args.get("batch_id").and_then(Value::as_str)),
            "batch_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let undone_id = match batch_opt {
            Some(bid) => match self.state.undo_organization(bid) {
                Ok(()) => bid,
                Err(e) => return map_core_error(req, e),
            },
            None => match self.state.undo_last_organization() {
                Ok(bid) => bid,
                Err(e) => return map_core_error(req, e),
            },
        };
        let payload = json!({ "undone_batch_id": undone_id.to_string() });
        let evt = self.emit_event(
            "organization.undone",
            Some(&req.request_id),
            TargetRef::batch(undone_id.to_string()),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }

    fn exec_organization_snapshot(
        &self,
        caller: &CallerIdentity,
        req: &ActionRequest,
    ) -> ActionResponse {
        // Strictly excludes Private windows/tabs, cookies, DOM bodies, form drafts, and notes.
        let scoped_win = match caller {
            CallerIdentity::OrganizeGrant { grant_id, .. } => self
                .organize_grants
                .get(grant_id)
                .and_then(|g| g.scope.window_id),
            _ => None,
        };
        let scoped_ws = match caller {
            CallerIdentity::OrganizeGrant { grant_id, .. } => self
                .organize_grants
                .get(grant_id)
                .and_then(|g| g.scope.workspace_id),
            _ => None,
        };

        let mut folders: Vec<Value> = Vec::new();
        let mut seen_scopes = std::collections::BTreeSet::new();
        let windows: Vec<Value> = self
            .state
            .windows()
            .into_iter()
            .filter(|w| !w.is_private())
            .filter(|w| scoped_win.is_none_or(|sw| w.id == sw))
            .filter(|w| scoped_ws.is_none_or(|sws| w.workspace_id == Some(sws)))
            .map(|w| {
                let scope = w
                    .workspace_id
                    .map(OrgScope::Workspace)
                    .unwrap_or(OrgScope::Window(w.id));
                if seen_scopes.insert(scope) {
                    for (idx, f) in self.state.top_level_folders(scope).into_iter().enumerate() {
                        folders.push(json!({
                            "folder_id": f.id.to_string(),
                            "parent_folder_id": f.parent_folder_id.map(|p| p.to_string()),
                            "window_id": w.id.to_string(),
                            "workspace_id": w.workspace_id.map(|ws| ws.to_string()),
                            "title": f.title,
                            "kind": f.kind,
                            "collapsed": f.collapsed,
                            "depth": 1,
                            "index": idx,
                            "tab_ids": f.tabs.iter().map(ToString::to_string).collect::<Vec<_>>(),
                            "pin_ids": f.pins.iter().map(ToString::to_string).collect::<Vec<_>>(),
                        }));
                        for (cidx, &cid) in f.child_folders.iter().enumerate() {
                            if let Some(cf) = self.state.folder(cid) {
                                folders.push(json!({
                                    "folder_id": cf.id.to_string(),
                                    "parent_folder_id": cf.parent_folder_id.map(|p| p.to_string()),
                                    "window_id": w.id.to_string(),
                                    "workspace_id": w.workspace_id.map(|ws| ws.to_string()),
                                    "title": cf.title,
                                    "kind": cf.kind,
                                    "collapsed": cf.collapsed,
                                    "depth": 2,
                                    "index": cidx,
                                    "tab_ids": cf.tabs.iter().map(ToString::to_string).collect::<Vec<_>>(),
                                    "pin_ids": cf.pins.iter().map(ToString::to_string).collect::<Vec<_>>(),
                                }));
                            }
                        }
                    }
                }
                let tabs: Vec<Value> = w
                    .tabs
                    .iter()
                    .filter_map(|tid| self.state.tab(*tid))
                    .map(|t| {
                        let folder_id = self.state.effective_tab_folder(t.id);
                        json!({
                            "tab_id": t.id.to_string(),
                            "folder_id": folder_id.map(|f| f.to_string()),
                            "pin_id": t.pin_id.map(|p| p.to_string()),
                            "title": t.title,
                            "url": t.current_url,
                            "profile_id": t.profile_id.to_string(),
                            "tier": t.tier(),
                            "is_pinned": t.is_pinned(),
                            "split_pair_id": t.split_pair_id.map(|p| p.to_string()),
                        })
                    })
                    .collect();
                json!({
                    "window_id": w.id.to_string(),
                    "workspace_id": w.workspace_id.map(|ws| ws.to_string()),
                    "tabs": tabs,
                    "slot": w.slot,
                })
            })
            .collect();

        let workspaces: Vec<Value> = self
            .state
            .workspaces()
            .into_iter()
            .filter(|ws| scoped_ws.is_none_or(|s| ws.id == s))
            .map(|ws| {
                json!({
                    "workspace_id": ws.id.to_string(),
                    "name": ws.name,
                    "assigned_profile_id": ws.assigned_profile_id.map(|p| p.to_string()),
                })
            })
            .collect();

        ActionResponse::ok(
            req,
            json!({
                "workspaces": workspaces,
                "windows": windows,
                "folders": folders,
                "global_pins": self.state.global_pins(),
            }),
        )
    }

    fn exec_organization_apply(&mut self, req: &ActionRequest) -> ActionResponse {
        let label = req
            .args
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("organization.apply")
            .to_owned();
        let dry_run = req.dry_run
            || req
                .args
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let Some(ops_val) = req.args.get("ops") else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "organization.apply requires array parameter 'ops'",
            );
        };
        let ops: Vec<OrgOp> = match serde_json::from_value(ops_val.clone()) {
            Ok(v) => v,
            Err(e) => {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_ops",
                    format!("failed to decode organization ops: {e}"),
                );
            }
        };
        let outcome =
            match self
                .state
                .apply_organization_batch(label, &ops, dry_run, Some(&mut self.engine))
            {
                Ok(o) => o,
                Err(e) => return map_core_error(req, e),
            };
        let _ = self.state.process_engine_events(&mut self.engine);
        ActionResponse::ok(
            req,
            json!({
                "batch_id": outcome.batch_id.map(|b| b.to_string()),
                "dry_run": outcome.dry_run,
                "created_folders": outcome.created_folders.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "created_pins": outcome.created_pins.iter().map(ToString::to_string).collect::<Vec<_>>(),
                "stashed_tabs": outcome.stashed_tabs.iter().map(ToString::to_string).collect::<Vec<_>>(),
            }),
        )
    }

    fn exec_folder_create(&mut self, req: &ActionRequest) -> ActionResponse {
        let scope = match resolve_org_scope(&self.state, req) {
            Ok(s) => s,
            Err(resp) => return *resp,
        };
        let Some(title) = req.args.get("title").and_then(Value::as_str) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "folder.create requires 'title'",
            );
        };
        let parent = match parse_optional_id::<FolderId>(
            req.args.get("parent_folder_id").and_then(Value::as_str),
            "parent_folder_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let kind = match req.args.get("kind").and_then(Value::as_str) {
            Some("stashed") => FolderKind::Stashed,
            Some("dynamic") => FolderKind::Dynamic,
            _ => FolderKind::Pinned,
        };
        let collapsed = req
            .args
            .get("collapsed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match self
            .state
            .create_folder(scope, parent, title, kind, collapsed)
        {
            Ok(fid) => ActionResponse::ok(req, json!({ "folder_id": fid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_folder_rename(&mut self, req: &ActionRequest) -> ActionResponse {
        let fid = match resolve_folder_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(title) = req.args.get("title").and_then(Value::as_str) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "folder.rename requires 'title'",
            );
        };
        match self.state.rename_folder(fid, title) {
            Ok(()) => {
                ActionResponse::ok(req, json!({ "folder_id": fid.to_string(), "title": title }))
            }
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_folder_move(&mut self, req: &ActionRequest) -> ActionResponse {
        let fid = match resolve_folder_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let parent = match parse_optional_id::<FolderId>(
            req.args.get("parent_folder_id").and_then(Value::as_str),
            "parent_folder_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.move_folder(fid, parent) {
            Ok(()) => ActionResponse::ok(req, json!({ "folder_id": fid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_folder_reorder(&mut self, req: &ActionRequest) -> ActionResponse {
        let fid = match resolve_folder_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(index) = req.args.get("index").and_then(Value::as_u64) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "folder.reorder requires integer parameter 'index'",
            );
        };
        match self.state.reorder_folder(fid, index as usize) {
            Ok(final_index) => ActionResponse::ok(
                req,
                json!({ "folder_id": fid.to_string(), "index": final_index }),
            ),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_folder_toggle(&mut self, req: &ActionRequest) -> ActionResponse {
        let fid = match resolve_folder_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let res = match req.args.get("collapsed").and_then(Value::as_bool) {
            Some(c) => self.state.set_folder_collapsed(fid, c).map(|()| c),
            None => self.state.toggle_folder(fid),
        };
        match res {
            Ok(collapsed) => ActionResponse::ok(
                req,
                json!({ "folder_id": fid.to_string(), "collapsed": collapsed }),
            ),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_folder_delete(&mut self, req: &ActionRequest) -> ActionResponse {
        let fid = match resolve_folder_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.delete_folder(fid) {
            Ok(()) => ActionResponse::ok(req, json!({ "deleted_folder_id": fid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_folder_reset_pins(&mut self, req: &ActionRequest) -> ActionResponse {
        let fid = match resolve_folder_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.reset_folder_pins(fid, Some(&mut self.engine)) {
            Ok(ids) => {
                let _ = self.state.process_engine_events(&mut self.engine);
                ActionResponse::ok(
                    req,
                    json!({ "reset_pins": ids.iter().map(ToString::to_string).collect::<Vec<_>>() }),
                )
            }
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_pin_add(&mut self, req: &ActionRequest) -> ActionResponse {
        if let Some(tab_str) = req
            .target
            .tab_id
            .as_deref()
            .or_else(|| req.args.get("tab_id").and_then(Value::as_str))
        {
            let Ok(tid) = TabId::from_str(tab_str) else {
                return ActionResponse::err(
                    req,
                    ActionStatus::StaleTarget,
                    "invalid_tab_id",
                    format!("malformed tab_id '{tab_str}'"),
                );
            };
            let fid = match parse_optional_id::<FolderId>(
                req.target
                    .folder_id
                    .as_deref()
                    .or_else(|| req.args.get("folder_id").and_then(Value::as_str)),
                "folder_id",
                req,
            ) {
                Ok(id) => id,
                Err(resp) => return *resp,
            };
            return match self.state.pin_tab(tid, fid) {
                Ok(pid) => ActionResponse::ok(req, json!({ "pin_id": pid.to_string() })),
                Err(e) => map_core_error(req, e),
            };
        }

        let scope = match resolve_org_scope(&self.state, req) {
            Ok(s) => s,
            Err(resp) => return *resp,
        };
        let fid = match parse_optional_id::<FolderId>(
            req.target
                .folder_id
                .as_deref()
                .or_else(|| req.args.get("folder_id").and_then(Value::as_str)),
            "folder_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(home_url) = req.args.get("home_url").and_then(Value::as_str) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "pin.add requires 'tab_id' or 'home_url'",
            );
        };
        let title = req
            .args
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(home_url);
        let profile_id = match parse_optional_id::<ProfileId>(
            req.target
                .profile_id
                .as_deref()
                .or_else(|| req.args.get("profile_id").and_then(Value::as_str)),
            "profile_id",
            req,
        ) {
            Ok(Some(pid)) => pid,
            Ok(None) => self.state.default_profile_id(),
            Err(resp) => return *resp,
        };
        match self.state.add_pin(scope, fid, title, home_url, profile_id) {
            Ok(pid) => ActionResponse::ok(req, json!({ "pin_id": pid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_pin_remove(&mut self, req: &ActionRequest) -> ActionResponse {
        let pid = match resolve_pin_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.unpin(pid) {
            Ok(tab_id) => ActionResponse::ok(
                req,
                json!({
                    "removed_pin_id": pid.to_string(),
                    "tab_id": tab_id.map(|t| t.to_string()),
                }),
            ),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_pin_set_home(&mut self, req: &ActionRequest) -> ActionResponse {
        let pid = match resolve_pin_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(home_url) = req.args.get("home_url").and_then(Value::as_str) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "pin.set_home requires 'home_url'",
            );
        };
        match self.state.set_pin_home(pid, home_url) {
            Ok(()) => ActionResponse::ok(req, json!({ "pin_id": pid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_pin_reset(&mut self, req: &ActionRequest) -> ActionResponse {
        let pid = match resolve_pin_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.reset_pin(pid, Some(&mut self.engine)) {
            Ok(()) => {
                let _ = self.state.process_engine_events(&mut self.engine);
                ActionResponse::ok(req, json!({ "pin_id": pid.to_string() }))
            }
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_pin_move(&mut self, req: &ActionRequest) -> ActionResponse {
        let pid = match resolve_pin_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let fid = match parse_optional_id::<FolderId>(
            req.args.get("folder_id").and_then(Value::as_str),
            "folder_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.move_pin(pid, fid) {
            Ok(()) => ActionResponse::ok(req, json!({ "pin_id": pid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_global_pin_add(&mut self, req: &ActionRequest) -> ActionResponse {
        let Some(home_url) = req.args.get("home_url").and_then(Value::as_str) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "global_pin.add requires 'home_url'",
            );
        };
        let title = req
            .args
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(home_url);
        let profile_id = match parse_optional_id::<ProfileId>(
            req.args.get("profile_id").and_then(Value::as_str),
            "profile_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.add_global_pin(title, home_url, profile_id) {
            Ok(pid) => ActionResponse::ok(req, json!({ "pin_id": pid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_global_pin_remove(&mut self, req: &ActionRequest) -> ActionResponse {
        let pid = match resolve_pin_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.remove_global_pin(pid) {
            Ok(()) => ActionResponse::ok(req, json!({ "removed_pin_id": pid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_global_pin_reorder(&mut self, req: &ActionRequest) -> ActionResponse {
        let pid = match resolve_pin_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let Some(index) = req.args.get("index").and_then(Value::as_u64) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "global_pin.reorder requires integer 'index'",
            );
        };
        match self.state.reorder_global_pin(pid, index as usize) {
            Ok(()) => ActionResponse::ok(req, json!({ "pin_id": pid.to_string() })),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_workspace_create(&mut self, req: &ActionRequest) -> ActionResponse {
        let Some(name) = req.args.get("name").and_then(Value::as_str) else {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "workspace.create requires 'name'",
            );
        };
        let profile_id = match parse_optional_id::<ProfileId>(
            req.args.get("profile_id").and_then(Value::as_str),
            "profile_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.create_workspace(name, profile_id, None, None) {
            Ok(ws_id) => ActionResponse::ok(
                req,
                json!({ "workspace_id": ws_id.to_string(), "name": name }),
            ),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_workspace_list(&self, req: &ActionRequest) -> ActionResponse {
        let workspaces: Vec<Value> = self
            .state
            .workspaces()
            .into_iter()
            .map(|ws| {
                json!({
                    "workspace_id": ws.id.to_string(),
                    "name": ws.name,
                    "assigned_profile_id": ws.assigned_profile_id.map(|p| p.to_string()),
                })
            })
            .collect();
        ActionResponse::ok(req, json!({ "workspaces": workspaces }))
    }

    fn exec_tab_hibernate(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.hibernate_tab(tab_id, &mut self.engine) {
            Ok(()) => {
                let _ = self.state.process_engine_events(&mut self.engine);
                ActionResponse::ok(req, json!({ "tab_id": tab_id.to_string() }))
            }
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_tab_wake(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        match self.state.wake_tab(tab_id, &mut self.engine) {
            Ok(vid) => {
                let _ = self.state.process_engine_events(&mut self.engine);
                ActionResponse::ok(
                    req,
                    json!({ "tab_id": tab_id.to_string(), "view_id": vid.to_string() }),
                )
            }
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_tab_keep_awake(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_id = match resolve_tab_id(req) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        let keep = req
            .args
            .get("keep_awake")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        match self
            .state
            .set_tab_keep_awake(tab_id, keep, Some(&mut self.engine))
        {
            Ok(()) => ActionResponse::ok(
                req,
                json!({ "tab_id": tab_id.to_string(), "keep_awake": keep }),
            ),
            Err(e) => map_core_error(req, e),
        }
    }

    fn exec_loan_read(&mut self, caller: &CallerIdentity, req: &ActionRequest) -> ActionResponse {
        let CallerIdentity::Loan { loan_id } = caller else {
            return ActionResponse::err(
                req,
                ActionStatus::Denied,
                "loan_identity_required",
                "loan.read requires a Loan caller identity",
            );
        };
        let Some(rec) = self.loans.get(loan_id).cloned() else {
            return ActionResponse::err(
                req,
                ActionStatus::Denied,
                "loan_not_found",
                "loan is no longer active",
            );
        };
        let Some(tab) = self.state.tab(rec.scope.tab_id) else {
            self.revoke_loan(loan_id);
            return ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "loan_tab_closed",
                "loan source tab was closed",
            );
        };
        if tab.is_private {
            self.revoke_loan(loan_id);
            return ActionResponse::err(
                req,
                ActionStatus::Denied,
                "private_tab_forbidden",
                "cannot read loan from a Private tab",
            );
        }
        if let Some(expected_doc) = rec.scope.document_id
            && tab.current_document_id != Some(expected_doc)
        {
            self.revoke_loan(loan_id);
            return ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "loan_document_replaced",
                "loan source document navigated or was replaced",
            );
        }
        ActionResponse::ok(
            req,
            json!({
                "loan_id": rec.loan_id,
                "tab_id": rec.scope.tab_id.to_string(),
                "text": rec.scope.text_snapshot,
            }),
        )
    }

    fn exec_private_step_enter(&mut self, req: &ActionRequest) -> ActionResponse {
        let tab_opt = match parse_optional_id::<TabId>(
            req.target
                .tab_id
                .as_deref()
                .or_else(|| req.args.get("tab_id").and_then(Value::as_str)),
            "tab_id",
            req,
        ) {
            Ok(id) => id,
            Err(resp) => return *resp,
        };
        self.enter_private_step(tab_opt);
        let payload = json!({
            "global": tab_opt.is_none(),
            "tab_id": tab_opt.map(|t| t.to_string()),
        });
        let evt = self.emit_event(
            "private_step.entered",
            Some(&req.request_id),
            req.target.clone(),
            payload.clone(),
        );
        ActionResponse::ok(req, payload).with_events(vec![evt])
    }
}

fn is_hard_forbidden_for_non_owner(action: &ActionId) -> bool {
    matches!(
        action.domain_prefix(),
        "note" | "ext" | "auth" | "setup" | "shield" | "route" | "peek" | "panel"
    ) || action.as_str() == "setup.vault"
        || action.as_str() == "window.open_private"
        || action.as_str() == "supervision.decision_approve"
        || action.as_str() == "supervision.decision_deny"
}

fn parse_optional_id<T: FromStr>(
    raw: Option<&str>,
    field: &str,
    req: &ActionRequest,
) -> Result<Option<T>, Box<ActionResponse>> {
    match raw {
        None => Ok(None),
        Some(s) => T::from_str(s).map(Some).map_err(|_| {
            Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "invalid_target_id",
                format!("malformed {field} '{s}'"),
            ))
        }),
    }
}

fn resolve_window_id(
    state: &BrowserState,
    req: &ActionRequest,
    allow_focused_fallback: bool,
) -> Result<WindowId, Box<ActionResponse>> {
    if let Some(s) = req
        .target
        .window_id
        .as_deref()
        .or_else(|| req.args.get("window_id").and_then(Value::as_str))
    {
        return WindowId::from_str(s).map_err(|_| {
            Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "invalid_window_id",
                format!("malformed window_id '{s}'"),
            ))
        });
    }
    if allow_focused_fallback && let Some(fid) = state.focused_window_id() {
        return Ok(fid);
    }
    Err(Box::new(ActionResponse::err(
        req,
        ActionStatus::StaleTarget,
        "missing_window_target",
        "no target window_id specified or focused",
    )))
}

fn resolve_tab_id(req: &ActionRequest) -> Result<TabId, Box<ActionResponse>> {
    let Some(s) = req
        .target
        .tab_id
        .as_deref()
        .or_else(|| req.args.get("tab_id").and_then(Value::as_str))
    else {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "missing_tab_target",
            "no target tab_id specified",
        )));
    };
    TabId::from_str(s).map_err(|_| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "invalid_tab_id",
            format!("malformed tab_id '{s}'"),
        ))
    })
}

fn resolve_folder_id(req: &ActionRequest) -> Result<FolderId, Box<ActionResponse>> {
    let Some(s) = req
        .target
        .folder_id
        .as_deref()
        .or_else(|| req.args.get("folder_id").and_then(Value::as_str))
    else {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "missing_folder_target",
            "no target folder_id specified",
        )));
    };
    FolderId::from_str(s).map_err(|_| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "invalid_folder_id",
            format!("malformed folder_id '{s}'"),
        ))
    })
}

fn resolve_pin_id(req: &ActionRequest) -> Result<PinId, Box<ActionResponse>> {
    let Some(s) = req
        .target
        .pin_id
        .as_deref()
        .or_else(|| req.args.get("pin_id").and_then(Value::as_str))
    else {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "missing_pin_target",
            "no target pin_id specified",
        )));
    };
    PinId::from_str(s).map_err(|_| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "invalid_pin_id",
            format!("malformed pin_id '{s}'"),
        ))
    })
}

fn resolve_org_scope(
    state: &BrowserState,
    req: &ActionRequest,
) -> Result<OrgScope, Box<ActionResponse>> {
    if let Some(ws_str) = req
        .target
        .workspace_id
        .as_deref()
        .or_else(|| req.args.get("workspace_id").and_then(Value::as_str))
    {
        let ws_id = WorkspaceId::from_str(ws_str).map_err(|_| {
            Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "invalid_workspace_id",
                format!("malformed workspace_id '{ws_str}'"),
            ))
        })?;
        return Ok(OrgScope::Workspace(ws_id));
    }
    let win_id = resolve_window_id(state, req, false)?;
    Ok(OrgScope::Window(win_id))
}

fn map_core_error(req: &ActionRequest, err: CoreError) -> ActionResponse {
    let status = match &err {
        CoreError::UnknownWindow(_)
        | CoreError::UnknownTab(_)
        | CoreError::UnknownProfile(_)
        | CoreError::UnknownProfileName(_)
        | CoreError::UnknownWorkspace(_)
        | CoreError::UnknownPin(_)
        | CoreError::UnknownFolder(_)
        | CoreError::UnknownSplitPair(_)
        | CoreError::UnknownBatch(_)
        | CoreError::TabNotInWindow { .. }
        | CoreError::TabNotLive(_)
        | CoreError::NothingToUndo
        | CoreError::WindowNotSplit(_)
        | CoreError::WindowEmpty(_) => ActionStatus::StaleTarget,
        CoreError::PrivacyBoundaryViolation { .. }
        | CoreError::PrivateWindowCannotStash(_)
        | CoreError::TabProtected { .. } => ActionStatus::Denied,
        _ => ActionStatus::Unsupported,
    };
    ActionResponse::err(req, status, "core_error", err.to_string())
}
