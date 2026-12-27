//! Passkey modal, agent trust surfaces, vault autofill, RAM engine & MV3 extensions (`Wave D2`).

use std::sync::Arc;
use std::time::Duration;

use gpui::{AppContext, ClipboardItem, Context, FocusHandle, KeyDownEvent, Window};
use omasium_config::PanelTab;
use omasium_core::TabId;
use omasium_engine::ViewId;
use omasium_omarchy::MprisCommand;
use omasium_webauthn::{CeremonyContext, TrustedFrameContext, WebAuthnRequest};

use crate::Shell;
use crate::agent_access;
use crate::shell::broker_bridge::BrokerUiEffects;
use crate::shell::cef_engine::Page;
use crate::shell::host_protocol::HostCommand;
use crate::shell::origin::{host_from_url, tab_display_label};
use crate::shell::panel::RightPanelSurface;
use crate::shell::passkey_modal::{
    PasskeyKeyAction, PasskeyModalSession, PasskeyPreviewStage, classify_passkey_key,
};
use crate::shell::reader_view::ReaderTabState;
use crate::shell::trust_surfaces::{GrantScope, LoanDuration, TrustModalState};
use crate::shell::vault_picker::VaultPickerSession;
use crate::shell::views::OverlayKind;
use crate::web::LiveHost;

impl Shell {
    // -------------------------------------------------------------------------
    // Native Omarchy-Themed GPUI Passkey Modal & Private Step (`BWB-1691`)
    // -------------------------------------------------------------------------

    #[must_use]
    pub(crate) fn active_passkey_session(&self) -> Option<&PasskeyModalSession> {
        self.passkey_session.as_ref()
    }

    #[must_use]
    pub(crate) fn passkey_modal_focus(&self) -> &FocusHandle {
        &self.passkey_modal_focus
    }

    #[must_use]
    pub(crate) fn is_private_step_active(&self) -> bool {
        !self.native_passkeys.is_empty()
            || self
                .passkey_session
                .as_ref()
                .is_some_and(PasskeyModalSession::is_private_step_active)
            || self.chrome.overlay == Some(OverlayKind::PasskeyModal)
            || self.supervision.is_private_step_active()
    }

    pub(crate) fn sync_broker_private_step(&self) {
        let active = self.is_private_step_active();
        if active {
            self.cdp_bridge.fail_all_pending("Private Step started");
        }
        self.private_step_guard.set_active(active);
    }

    // -------------------------------------------------------------------------
    // Wave 5 · External Agent Trust Surfaces, Lending, Private Hand-off & Bar Chip
    // -------------------------------------------------------------------------

    #[must_use]
    pub(crate) fn active_trust_modal(&self) -> Option<&TrustModalState> {
        self.supervision.active_modal.as_ref()
    }

    #[must_use]
    pub(crate) fn trust_modal_focus(&self) -> &FocusHandle {
        &self.trust_modal_focus
    }

    pub(crate) fn active_tab_loan_preview_text(&self) -> (String, String, String) {
        let url = self.committed_address().to_owned();
        let title = self
            .active_view()
            .map(|v| v.title.clone())
            .filter(|t| !t.is_empty())
            .or_else(|| self.controller.active_tab().map(|t| t.title.clone()))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| tab_display_label("", &url));
        if let Some(reader) = self.active_reader_state()
            && !reader.loading
        {
            return (
                title,
                url,
                reader.markdown_for_copy(omasium_config::ReaderCopyFormat::Body),
            );
        }
        let source = self.build_reader_source_for_active_tab();
        let extracted =
            ReaderTabState::from_source(source, &self.config_manager.config().reader, false);
        let md = extracted.markdown_for_copy(omasium_config::ReaderCopyFormat::Body);
        (title, url, md)
    }

    pub(crate) fn open_lend_tab_modal_for_active(
        &mut self,
        client_label: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_id) = self.controller.active_tab_id() else {
            self.show_toast("No active tab to lend", window, cx);
            return;
        };
        if self.controller.is_private_workspace_active() {
            self.show_toast("Private tabs cannot be lent to external agents", window, cx);
            return;
        }
        let (title, url, raw_text) = self.active_tab_loan_preview_text();
        let origin = host_from_url(&url);
        let origin_display = if origin.is_empty() { url } else { origin };
        self.supervision.open_lend_tab_modal(
            tab_id,
            client_label.unwrap_or_else(|| "External CLI / MCP Client".to_owned()),
            title,
            origin_display,
            &raw_text,
        );
        self.chrome.open_overlay(OverlayKind::TrustModal);
        self.suspend_page_interaction(window, cx);
        self.trust_modal_focus.focus(window, cx);
        self.sync_broker_private_step();
        if let (Some(vid), Some(sender)) = (
            self.controller.active_view_id(),
            self.host.as_ref().map(LiveHost::sender),
        ) {
            let bridge = Arc::clone(&self.cdp_bridge);
            let view_raw = vid.raw();
            cx.spawn(async move |this, cx| {
                let fetched = cx
                    .background_executor()
                    .spawn(async move {
                        let val = bridge
                            .call(
                                &sender,
                                view_raw,
                                "Runtime.evaluate",
                                serde_json::json!({
                                    "expression": "document.body ? document.body.innerText : ''",
                                    "returnByValue": true
                                }),
                                None,
                                Duration::from_secs(2),
                            )
                            .ok()?;
                        val.pointer("/result/value")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .await;
                if let Some(live_text) = fetched
                    && !live_text.trim().is_empty()
                {
                    let _ = this.update(cx, |shell, cx| {
                        shell
                            .supervision
                            .update_lend_tab_preview(tab_id, &live_text);
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_pairing_consent_modal_for_tab(
        &mut self,
        target_tab: Option<TabId>,
        client_label: String,
        requested_action: String,
        reason: String,
        grant_scope: GrantScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let active_tab_id = self.controller.active_tab_id();
        let tab_id = target_tab
            .or(active_tab_id)
            .unwrap_or_else(|| TabId::from_ulid(omasium_core::Ulid::from_u128(1)));
        let origin = match grant_scope {
            GrantScope::Organize => {
                let ws = self.controller.workspace_chip_label();
                let profile = self.controller.active_profile_name();
                if ws.eq_ignore_ascii_case(&profile) {
                    profile
                } else {
                    format!("{ws} ({profile})")
                }
            }
            GrantScope::Browse => {
                let (url, tab_title) = if let Some(tab) = self.controller.tab(tab_id) {
                    (tab.current_url.clone(), tab.title.clone())
                } else {
                    (self.committed_address().to_owned(), String::new())
                };
                let safe_origin = omasium_automation::redact_url_origin(&url);
                let host = host_from_url(&url);
                let base_origin = if !host.is_empty() { host } else { safe_origin };
                if active_tab_id.is_some_and(|active| active != tab_id) {
                    let label = tab_display_label(&tab_title, &base_origin);
                    format!("{base_origin} (background tab: {label})")
                } else {
                    base_origin
                }
            }
        };
        self.access.pending = None;
        let decision_id = self.supervision.request_scoped_grant_modal(
            tab_id,
            client_label,
            requested_action,
            origin,
            reason,
            grant_scope,
        );
        self.chrome.open_overlay(OverlayKind::TrustModal);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.trust_modal_focus.focus(window, cx);
        self.sync_broker_private_step();
        cx.notify();
        decision_id
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_canvas_view_consent_modal(
        &mut self,
        tab_id: TabId,
        client_label: String,
        origin: String,
        canvas_node_id: String,
        region_width: u32,
        region_height: u32,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        self.access.pending_canvas = None;
        let decision_id = self.supervision.request_canvas_view_modal(
            tab_id,
            client_label,
            origin,
            canvas_node_id,
            region_width,
            region_height,
            reason,
        );
        self.chrome.open_overlay(OverlayKind::TrustModal);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.trust_modal_focus.focus(window, cx);
        self.sync_broker_private_step();
        cx.notify();
        decision_id
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_file_picker_consent_modal(
        &mut self,
        tab_id: TabId,
        client_label: String,
        origin: String,
        element_node_id: String,
        input_label: String,
        accept_hint: String,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        self.access.pending_file = None;
        let decision_id = self.supervision.request_file_picker_modal(
            tab_id,
            client_label,
            origin,
            element_node_id,
            input_label,
            accept_hint,
            reason,
        );
        self.chrome.open_overlay(OverlayKind::TrustModal);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.trust_modal_focus.focus(window, cx);
        self.sync_broker_private_step();
        cx.notify();
        decision_id
    }

    pub(crate) fn enter_private_handoff_modal(
        &mut self,
        tab_id: TabId,
        origin: String,
        reason: omasium_omarchy::WaitingReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let session_id = self
            .supervision
            .enter_private_handoff(tab_id, origin, reason);
        self.access.invalidate_scoped_grants_for(None);
        self.chrome.toast_message = None;
        self.chrome.open_overlay(OverlayKind::TrustModal);
        self.suspend_page_interaction(window, cx);
        self.trust_modal_focus.focus(window, cx);
        self.sync_broker_private_step();
        cx.notify();
        session_id
    }

    pub(crate) fn set_lend_modal_duration(
        &mut self,
        duration: LoanDuration,
        cx: &mut Context<Self>,
    ) {
        self.supervision.set_lend_duration(duration);
        cx.notify();
    }

    pub(crate) fn approve_trust_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.accept_access(false, window, cx) {
            self.finish_approval(window, cx);
        }
    }

    pub(crate) fn remember_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.accept_access(true, window, cx) {
            self.finish_approval(window, cx);
        }
    }

    fn finish_approval(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let approved = self.supervision.approve_active_modal();
        self.close_trust_overlay(window, cx);
        self.sync_broker_private_step();
        if let Some(sess) = approved {
            self.show_toast(
                format!("Approved {} · {}", sess.client_label, sess.state.summary()),
                window,
                cx,
            );
        }
        self.focus_page(window, cx);
        cx.notify();
    }

    fn close_trust_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.access.pending = None;
        self.access.pending_canvas = None;
        self.access.pending_file = None;
        if self.chrome.overlay == Some(OverlayKind::TrustModal) {
            self.chrome.overlay = None;
            self.page_input
                .update(cx, |p, cx| p.resume_from_overlay(window, cx));
        }
    }

    pub(crate) fn deny_trust_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record_denied_scoped_consent();
        self.supervision.deny_active_modal();
        self.close_trust_overlay(window, cx);
        self.sync_broker_private_step();
        self.focus_page(window, cx);
        cx.notify();
    }

    pub(crate) fn take_over_agent_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pause_access(&session_id, true, cx);
        self.supervision.take_over_session(&session_id);
        self.set_agent_tabs_paused_for_session(&session_id, true, cx);
        if self.chrome.overlay == Some(OverlayKind::TrustModal)
            && self.supervision.active_modal.is_none()
        {
            self.close_trust_overlay(window, cx);
            self.focus_page(window, cx);
        }
        self.sync_broker_private_step();
        self.show_toast("You took over control (external agent paused)", window, cx);
        cx.notify();
    }

    pub(crate) fn hand_back_agent_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pause_access(&session_id, false, cx);
        self.supervision.hand_back_session(&session_id);
        self.set_agent_tabs_paused_for_session(&session_id, false, cx);
        self.sync_broker_private_step();
        self.show_toast("Handed control back to connected agent", window, cx);
        cx.notify();
    }

    pub(crate) fn disconnect_agent_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.revoke_access(Some(&session_id), window, cx) {
            return;
        }
        self.supervision.disconnect_session(&session_id);
        self.clear_agent_tabs_for_session(Some(&session_id), window, cx);
        if self.chrome.overlay == Some(OverlayKind::TrustModal)
            && self.supervision.active_modal.is_none()
        {
            self.close_trust_overlay(window, cx);
            self.focus_page(window, cx);
        }
        self.sync_broker_private_step();
        self.show_toast("Disconnected external agent session", window, cx);
        cx.notify();
    }

    pub(crate) fn disconnect_all_agent_sessions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.revoke_access(None, window, cx) {
            return;
        }
        self.supervision.disconnect_all();
        self.clear_agent_tabs_for_session(None, window, cx);
        if self.chrome.overlay == Some(OverlayKind::TrustModal) {
            self.close_trust_overlay(window, cx);
            self.focus_page(window, cx);
        }
        self.sync_broker_private_step();
        self.show_toast(
            "Disconnected agents and cleared saved approvals",
            window,
            cx,
        );
        cx.notify();
    }

    pub(crate) fn handle_supervision_broker_action(
        &mut self,
        caller: &omasium_broker::CallerIdentity,
        req: &omasium_protocol::ActionRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> omasium_protocol::ActionResponse {
        match req.action.as_str() {
            "supervision.status" => {
                let sessions: Vec<_> = self
                    .supervision
                    .sessions()
                    .into_iter()
                    .map(|s| {
                        serde_json::json!({
                            "session_id": s.session_id,
                            "client_label": s.client_label,
                            "tab_id": s.tab_id.to_string(),
                            "origin": s.origin,
                            "state": s.state.state_label(),
                            "summary": s.state.summary(),
                        })
                    })
                    .collect();
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "private_step_active": self.is_private_step_active(),
                        "bar_chip": self.supervision.bar_chip_state(),
                        "sessions": sessions,
                    }),
                )
            }
            "supervision.request_grant" => {
                let requested_action = req
                    .args
                    .get("requested_action")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("page.snapshot")
                    .to_owned();
                let reason = req
                    .args
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("External client requested scoped access to this tab.")
                    .to_owned();
                let caller_sum = caller.summary();
                let client_label = req
                    .args
                    .get("client_label")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or(caller_sum.label)
                    .unwrap_or(caller_sum.id);
                let target_tab = req
                    .target
                    .tab_id
                    .as_deref()
                    .or_else(|| req.args.get("tab_id").and_then(serde_json::Value::as_str))
                    .and_then(|raw| raw.parse::<TabId>().ok())
                    .filter(|&tid| self.controller.tab(tid).is_some());
                let grant_scope = match req.args.get("scope").and_then(serde_json::Value::as_str) {
                    Some("organize" | "organization") => GrantScope::Organize,
                    _ if agent_access::is_organize_only(&requested_action) => GrantScope::Organize,
                    _ => GrantScope::Browse,
                };
                let decision_id = self.open_pairing_consent_modal_for_tab(
                    target_tab,
                    client_label,
                    requested_action,
                    reason,
                    grant_scope,
                    window,
                    cx,
                );
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "pending_decision": true,
                        "decision_id": decision_id,
                    }),
                )
            }
            "supervision.request_loan" => {
                let caller_sum = caller.summary();
                let client_label = req
                    .args
                    .get("client_label")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or(caller_sum.label)
                    .or(Some(caller_sum.id));
                self.open_lend_tab_modal_for_active(client_label, window, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "pending_decision": true,
                        "modal": "lend_tab",
                    }),
                )
            }
            "supervision.private_step_enter" => {
                if !caller.is_owner() {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "owner_only_action",
                        "entering Private Hand-off requires owner authority",
                    );
                }
                let Some(tab_id) = self.controller.active_tab_id() else {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::StaleTarget,
                        "no_active_tab",
                        "no active tab available for Private Hand-off",
                    );
                };
                let url = self.committed_address().to_owned();
                let host = host_from_url(&url);
                let origin = if host.is_empty() { url } else { host };
                let reason = match req.args.get("reason").and_then(serde_json::Value::as_str) {
                    Some("two_factor") | Some("2fa") => omasium_omarchy::WaitingReason::TwoFactor,
                    Some("passkey") => omasium_omarchy::WaitingReason::Passkey,
                    Some("payment") => omasium_omarchy::WaitingReason::Payment,
                    Some("captcha") => omasium_omarchy::WaitingReason::Captcha,
                    _ => omasium_omarchy::WaitingReason::PrivateHandoff,
                };
                let sid = self.enter_private_handoff_modal(tab_id, origin, reason, window, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "session_id": sid,
                        "private_step_active": true,
                    }),
                )
            }
            "supervision.decision_approve" | "supervision.private_step_resume" => {
                if !caller.is_owner() {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "human_decision_required",
                        "external clients cannot self-approve decisions or resume from Private Hand-off",
                    );
                }
                self.approve_trust_modal(window, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "resolved": "approved",
                        "bar_chip": self.supervision.bar_chip_state(),
                    }),
                )
            }
            "supervision.decision_deny" => {
                if !caller.is_owner() {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "human_decision_required",
                        "external clients cannot resolve broker trust decisions",
                    );
                }
                self.deny_trust_modal(window, cx);
                omasium_protocol::ActionResponse::ok(
                    req,
                    serde_json::json!({
                        "resolved": "denied",
                        "bar_chip": self.supervision.bar_chip_state(),
                    }),
                )
            }
            "loan.read" => {
                if self.is_private_step_active() {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "private_step_suspended",
                        "loan reads are suspended during an active Private Step",
                    );
                }
                let tab_id = req
                    .target
                    .tab_id
                    .as_deref()
                    .and_then(|s| s.parse::<TabId>().ok())
                    .or_else(|| self.controller.active_tab_id());
                let Some(tid) = tab_id else {
                    return omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::StaleTarget,
                        "no_active_tab",
                        "no active tab available for loan.read",
                    );
                };
                match self.supervision.consume_loan_for_tab(tid) {
                    Some((loan_id, text, duration)) => omasium_protocol::ActionResponse::ok(
                        req,
                        serde_json::json!({
                            "loan_id": loan_id,
                            "duration": duration.label(),
                            "ttl_secs": duration.ttl_secs(),
                            "text": text,
                        }),
                    ),
                    None => omasium_protocol::ActionResponse::err(
                        req,
                        omasium_protocol::ActionStatus::Denied,
                        "no_active_loan",
                        "no human-approved read-only loan exists for this tab",
                    ),
                }
            }
            _ => omasium_protocol::ActionResponse::err(
                req,
                omasium_protocol::ActionStatus::Unsupported,
                "unknown_supervision_action",
                "unsupported supervision action",
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_webauthn_request(
        &mut self,
        view_id: ViewId,
        request_id: String,
        frame_url: String,
        cross_origin: bool,
        permissions_policy_allowed: bool,
        request_json: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request = match WebAuthnRequest::from_envelope_json(&request_json) {
            Ok(req) => req,
            Err(err) => {
                self.send_host_command(HostCommand::WebAuthnReject {
                    request_id,
                    view_id: view_id.raw(),
                    dom_error_name: err.dom_exception_name().to_owned(),
                    message: err.to_string(),
                });
                return;
            }
        };

        if self.controller.active_view_id() != Some(view_id) {
            self.send_host_command(HostCommand::WebAuthnReject {
                request_id,
                view_id: view_id.raw(),
                dom_error_name: "NotAllowedError".to_owned(),
                message: "Activate the requesting tab before using a passkey.".to_owned(),
            });
            return;
        }
        if self.passkey_session.is_some() {
            self.finish_passkey_modal(None, window, cx);
        }

        let tab = self.controller.tab_by_view(view_id);
        let profile_name = self.controller.active_profile_name();
        let is_private_window =
            self.controller.view_is_private(view_id) || tab.is_some_and(|t| t.is_private);
        let top_level_url = tab.map(|t| t.current_url.clone()).filter(|u| !u.is_empty());

        let frame = if cross_origin {
            let top = top_level_url.unwrap_or_else(|| frame_url.clone());
            TrustedFrameContext::iframe(
                top,
                frame_url,
                permissions_policy_allowed,
                permissions_policy_allowed,
            )
        } else {
            TrustedFrameContext {
                frame_url,
                top_level_url: None,
                permissions_policy_create: permissions_policy_allowed,
                permissions_policy_get: permissions_policy_allowed,
            }
        };

        let ctx = CeremonyContext::owner_top_level(profile_name, "")
            .with_frame(frame)
            .with_private_window(is_private_window);

        match PasskeyModalSession::chromium_request(request_id.clone(), view_id, ctx, request) {
            Ok(command) => {
                let pending = (view_id, request_id);
                self.native_passkeys.insert(pending.clone());
                self.sync_broker_private_step();
                self.send_host_command(command);
                self.check_phone_passkeys(Some(pending), cx);
                cx.notify();
            }
            Err(err) => {
                self.send_host_command(HostCommand::WebAuthnReject {
                    request_id,
                    view_id: view_id.raw(),
                    dom_error_name: err.dom_exception_name().to_owned(),
                    message: err.to_string(),
                });
            }
        }
    }

    /// Leave the system prompt and its keyboard focus alone. A slow request
    /// can outlive a tab switch, cancellation or retry, so re-check its identity.
    pub(crate) fn check_phone_passkeys(
        &mut self,
        request: Option<(ViewId, String)>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let current = |shell: &Shell| {
                request.as_ref().is_none_or(|key| {
                    shell.native_passkeys.contains(key)
                        && shell.controller.active_view_id() == Some(key.0)
                })
            };
            if request.is_some() {
                cx.background_executor()
                    .timer(Duration::from_secs(12))
                    .await;
                if !this
                    .read_with(cx, |shell, _| current(shell))
                    .unwrap_or(false)
                {
                    return;
                }
            }
            let bluetooth = cx
                .background_spawn(async { omasium_vault::diagnostics::phone_bluetooth() })
                .await;
            let _ = this.update(cx, |shell, cx| {
                if current(shell) && (request.is_none() || !bluetooth.ready) {
                    shell.show_timed_hint(bluetooth.phone_hint(), Duration::from_secs(7), cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn handle_webauthn_aborted(
        &mut self,
        view_id: ViewId,
        request_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.native_passkeys
            .remove(&(view_id, request_id.to_owned()));
        self.sync_broker_private_step();
        let matches = self
            .passkey_session
            .as_ref()
            .is_some_and(|s| s.matches_request(view_id, request_id));
        if matches {
            if let Some(session) = self.passkey_session.as_mut() {
                session.abort_by_page();
            }
            self.finish_passkey_modal(None, window, cx);
        }
    }

    pub(crate) fn abort_passkey_for_view(
        &mut self,
        view_id: ViewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.native_passkeys.retain(|(id, _)| *id != view_id);
        self.sync_broker_private_step();
        let matches = self
            .passkey_session
            .as_ref()
            .is_some_and(|s| s.view_id() == Some(view_id));
        if matches {
            if let Some(session) = self.passkey_session.as_mut() {
                session.abort_by_page();
            }
            self.finish_passkey_modal(None, window, cx);
        }
    }

    pub(crate) fn abort_live_passkey_on_disconnect(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.native_passkeys.clear();
        self.sync_broker_private_step();
        if self
            .passkey_session
            .as_ref()
            .is_some_and(|s| !s.is_preview())
        {
            if let Some(session) = self.passkey_session.as_mut() {
                session.abort_by_page();
            }
            self.finish_passkey_modal(None, window, cx);
        }
    }

    pub(crate) fn open_passkey_preview(
        &mut self,
        stage: PasskeyPreviewStage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let profile = self.controller.active_profile_name();
        let is_private = self.controller.active_tab().is_some_and(|t| t.is_private);
        match PasskeyModalSession::start_preview(profile, is_private, stage) {
            Ok(session) => {
                self.present_passkey_session(session, window, cx);
            }
            Err(err) => {
                self.show_toast(format!("Passkey preview error: {err}"), window, cx);
            }
        }
    }

    pub(crate) fn present_passkey_session(
        &mut self,
        session: PasskeyModalSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.address_editing = false;
        self.passkey_session = Some(session);
        self.chrome.open_overlay(OverlayKind::PasskeyModal);
        self.sync_broker_private_step();
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.passkey_modal_focus.focus(window, cx);
        self.start_passkey_poll_loop(window, cx);
        cx.notify();
    }

    pub(crate) fn start_passkey_poll_loop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.passkey_poll_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let keep_running = this.update_in(cx, |shell, window, cx| {
                    let Some(session) = shell.passkey_session.as_mut() else {
                        return false;
                    };
                    if session.is_preview() {
                        return true;
                    }
                    let prev_phase = session.phase().clone();
                    let (should_close, cmd) = session.poll();
                    if should_close {
                        if let Some(s) = shell.passkey_session.as_mut() {
                            s.acknowledge_private_step_resume();
                        }
                        shell.finish_passkey_modal(cmd, window, cx);
                        return false;
                    }
                    if let Some(s) = shell.passkey_session.as_ref()
                        && s.phase() != &prev_phase
                    {
                        cx.notify();
                    }
                    true
                });
                if !matches!(keep_running, Ok(true)) {
                    break;
                }
            }
        }));
    }

    pub(crate) fn handle_passkey_modal_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(phase) = self.passkey_session.as_ref().map(|s| s.phase().clone()) else {
            return false;
        };
        let ks = &event.keystroke;
        match classify_passkey_key(&phase, &ks.key, ks.key_char.as_deref(), ks.modifiers) {
            PasskeyKeyAction::Cancel => {
                self.cancel_passkey_modal(window, cx);
                true
            }
            PasskeyKeyAction::SubmitPin => {
                self.submit_passkey_pin(window, cx);
                true
            }
            PasskeyKeyAction::PinBackspace => {
                if let Some(session) = self.passkey_session.as_mut()
                    && session.pop_pin_char()
                {
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::PinClear => {
                if let Some(session) = self.passkey_session.as_mut() {
                    session.clear_pin();
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::PinAppend(text) => {
                if let Some(session) = self.passkey_session.as_mut()
                    && session.push_pin_text(&text)
                {
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::AccountPrev => {
                if let Some(session) = self.passkey_session.as_mut()
                    && session.step_account(true)
                {
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::AccountNext => {
                if let Some(session) = self.passkey_session.as_mut()
                    && session.step_account(false)
                {
                    cx.notify();
                }
                true
            }
            PasskeyKeyAction::AccountConfirm => {
                self.confirm_passkey_account(window, cx);
                true
            }
            PasskeyKeyAction::Retry => {
                self.retry_passkey_modal(window, cx);
                true
            }
            PasskeyKeyAction::Ignored => false,
        }
    }

    pub(crate) fn submit_passkey_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.passkey_session.as_mut() else {
            return;
        };
        let (should_close, cmd) = session.submit_pin();
        if should_close {
            session.acknowledge_private_step_resume();
            self.finish_passkey_modal(cmd, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn select_passkey_account(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.passkey_session.as_mut() else {
            return;
        };
        let (should_close, cmd) = session.select_account_index(index);
        if should_close {
            session.acknowledge_private_step_resume();
            self.finish_passkey_modal(cmd, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn confirm_passkey_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.passkey_session.as_mut() else {
            return;
        };
        let (should_close, cmd) = session.confirm_selected_account();
        if should_close {
            session.acknowledge_private_step_resume();
            self.finish_passkey_modal(cmd, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn retry_passkey_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.passkey_session.as_mut() else {
            return;
        };
        match session.retry() {
            Ok(()) => {
                self.passkey_modal_focus.focus(window, cx);
                cx.notify();
            }
            Err(err) => {
                self.show_toast(format!("Unable to retry passkey: {err}"), window, cx);
            }
        }
    }

    pub(crate) fn cancel_passkey_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cmd = self
            .passkey_session
            .as_mut()
            .and_then(PasskeyModalSession::cancel_by_user);
        self.finish_passkey_modal(cmd, window, cx);
    }

    pub(crate) fn fallback_passkey_to_chromium(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_preview = self
            .passkey_session
            .as_ref()
            .is_some_and(PasskeyModalSession::is_preview);
        let cmd = self
            .passkey_session
            .as_mut()
            .and_then(PasskeyModalSession::request_chromium_fallback);
        self.finish_passkey_modal(cmd, window, cx);
        if was_preview {
            self.show_toast("Fallback to Chromium WebAuthn dialog requested", window, cx);
        }
    }

    pub(crate) fn cancel_passkey_if_active(&mut self) {
        if self.passkey_session.is_some() {
            let cmd = self
                .passkey_session
                .as_mut()
                .and_then(PasskeyModalSession::cancel_by_user);
            self.passkey_poll_task = None;
            self.passkey_session = None;
            if let Some(cmd) = cmd {
                self.send_host_command(cmd);
            }
            if self.chrome.overlay == Some(OverlayKind::PasskeyModal) {
                self.chrome.overlay = None;
            }
            self.sync_broker_private_step();
        }
    }

    pub(crate) fn finish_passkey_modal(
        &mut self,
        cmd: Option<HostCommand>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.passkey_poll_task = None;
        self.passkey_session = None;
        if let Some(cmd) = cmd {
            self.send_host_command(cmd);
        }
        if self.chrome.overlay == Some(OverlayKind::PasskeyModal) {
            self.chrome.overlay = None;
        }
        self.sync_broker_private_step();
        if self.active_view().is_some() && !self.is_active_tab_in_reader() {
            if !self
                .page_input
                .update(cx, |p, cx| p.resume_from_overlay(window, cx))
            {
                self.focus_page(window, cx);
            }
        } else {
            self.focus_page(window, cx);
        }
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Wave 2 · Native GPUI Vault Autofill, Live RAM Engine & MV3 Extensions
    // -------------------------------------------------------------------------

    pub(crate) fn active_vault_session(&self) -> Option<&VaultPickerSession> {
        self.vault_session.as_ref()
    }

    pub(crate) fn vault_modal_focus(&self) -> &FocusHandle {
        &self.vault_modal_focus
    }

    pub(crate) fn open_vault_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.chrome.overlay == Some(OverlayKind::VaultPicker) {
            self.close_vault_picker(window, cx);
            return;
        }
        let committed_url = self.committed_address().to_owned();
        let profile_name = self.controller.active_profile_name();
        let is_private = self.controller.is_private_workspace_active();
        let vault_cfg = self.config_manager.config().vault.clone();
        let session = VaultPickerSession::evaluate_for_page(
            &committed_url,
            &profile_name,
            is_private,
            &vault_cfg,
        );
        self.vault_session = Some(session);
        self.cancel_held_ctrl_hints(cx);
        self.cancel_mru_cycle();
        self.address_editing = false;
        self.cancel_passkey_if_active();
        self.chrome.open_overlay(OverlayKind::VaultPicker);
        self.suspend_page_interaction(window, cx);
        self.page_input
            .update(cx, |p, cx| p.suspend_for_overlay(cx));
        self.vault_modal_focus.focus(window, cx);
        cx.notify();
    }

    pub(crate) fn close_vault_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.vault_session = None;
        if self.chrome.overlay == Some(OverlayKind::VaultPicker) {
            self.dismiss_overlay(None, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn step_vault_picker_selection(&mut self, reverse: bool, cx: &mut Context<Self>) {
        if let Some(session) = self.vault_session.as_mut() {
            session.step_selection(reverse);
            cx.notify();
        }
    }

    pub(crate) fn confirm_vault_autofill_selected(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idx = self.vault_session.as_ref().map_or(0, |s| s.selected);
        self.confirm_vault_autofill_index(idx, window, cx);
    }

    pub(crate) fn confirm_vault_autofill_index(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.vault_session.as_mut() else {
            return;
        };
        session.selected = idx;
        let Some(matched) = session.selected_credential().cloned() else {
            return;
        };
        let Some(view_id) = self.controller.active_view_id() else {
            self.close_vault_picker(window, cx);
            return;
        };
        let username = matched.credential.username.clone();
        let password = matched.credential.password.expose_secret().to_owned();
        let title = matched.credential.title.clone();
        self.send_host_command(HostCommand::FillVaultCredentials {
            view_id: view_id.raw(),
            username,
            password,
            submit: false,
        });
        self.close_vault_picker(window, cx);
        self.show_toast(format!("Filled credentials for {title}"), window, cx);
    }

    pub(crate) fn copy_vault_totp(&mut self, item_id: &str, cx: &mut Context<Self>) {
        let vault_cfg = self.config_manager.config().vault.clone();
        let result = self
            .vault_session
            .as_ref()
            .map(|s| s.fetch_totp_for_item(item_id, &vault_cfg));
        match result {
            Some(Ok(Some((code, clear_secs)))) => {
                let expected_code = code.clone();
                cx.write_to_clipboard(ClipboardItem::new_string(code));
                if let Some(session) = self.vault_session.as_mut() {
                    session.notice = Some(if clear_secs > 0 {
                        format!("TOTP copied (auto-clears in {clear_secs}s)")
                    } else {
                        "TOTP copied to clipboard".to_owned()
                    });
                }
                if clear_secs > 0 {
                    cx.spawn(async move |_this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_secs(clear_secs))
                            .await;
                        cx.update(|cx| {
                            if cx
                                .read_from_clipboard()
                                .and_then(|item| item.text())
                                .as_deref()
                                == Some(expected_code.as_str())
                            {
                                cx.write_to_clipboard(ClipboardItem::new_string(String::new()));
                            }
                        });
                    })
                    .detach();
                }
                cx.notify();
            }
            Some(Ok(None)) => {
                if let Some(session) = self.vault_session.as_mut() {
                    session.notice = Some("No TOTP code configured on this item".to_owned());
                }
                cx.notify();
            }
            Some(Err(err)) => {
                if let Some(session) = self.vault_session.as_mut() {
                    session.notice = Some(format!("TOTP error: {err}"));
                }
                cx.notify();
            }
            None => {}
        }
    }

    pub(crate) fn set_memory_preset(
        &mut self,
        preset: omasium_ram::MemoryPreset,
        cx: &mut Context<Self>,
    ) {
        self.controller.set_memory_preset(preset);
        cx.notify();
    }

    pub(crate) fn freeze_idle_tabs_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (count, effects) = self.controller.freeze_idle_tabs_now();
        self.apply_engine_effects(effects, window, cx);
        if count == 0 {
            self.show_toast("No unprotected idle tabs to freeze", window, cx);
        } else {
            self.show_toast(
                format!("Froze {count} idle tab(s) · click any to wake with zero reload"),
                window,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn tick_ram_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prune_expired_agent_tabs(window, cx);
        let (effects, report) = self.controller.tick_ram_engine();
        if !effects.is_empty() {
            self.apply_engine_effects(effects, window, cx);
        }
        if let Some(rep) = report
            && (!rep.freeze_requested.is_empty()
                || !rep.hibernation_requested.is_empty()
                || rep.pressure.changed)
        {
            cx.notify();
        } else if self.right_panel.open
            && self.right_panel.active_surface == RightPanelSurface::Tab(PanelTab::About)
        {
            cx.notify();
        }
    }

    pub(crate) fn sync_extensions_for_active_profile(&mut self) {
        let profile_key = self.controller.active_profile_name();
        self.extensions_manager.switch_profile(&profile_key);
    }

    pub(crate) fn install_extension_from_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.is_private_workspace_active() {
            self.show_toast("Extensions are disabled in Private workspaces", window, cx);
            return;
        }
        self.sync_extensions_for_active_profile();
        let raw_path = self.extension_path_input.read(cx).value().to_string();
        match self.extensions_manager.install_from_path(&raw_path) {
            Ok(label) => {
                self.extension_path_input.update(cx, |input, cx| {
                    input.set_value(String::new(), window, cx);
                });
                self.show_toast(
                    format!("Installed extension {label} · click Apply to load in engine"),
                    window,
                    cx,
                );
            }
            Err(err) => {
                self.show_toast(err, window, cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_extension_enabled(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sync_extensions_for_active_profile();
        let _ = self.extensions_manager.toggle_enabled(id);
        cx.notify();
    }

    pub(crate) fn toggle_extension_pinned(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sync_extensions_for_active_profile();
        let _ = self.extensions_manager.toggle_pinned(id);
        cx.notify();
    }

    pub(crate) fn cycle_extension_site_access(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sync_extensions_for_active_profile();
        let active_host = host_from_url(self.committed_address());
        let host_opt = (!active_host.is_empty()).then_some(active_host.as_str());
        let _ = self.extensions_manager.cycle_site_access(id, host_opt);
        cx.notify();
    }

    pub(crate) fn remove_extension(&mut self, id: &str, cx: &mut Context<Self>) {
        self.sync_extensions_for_active_profile();
        let _ = self.extensions_manager.remove(id);
        cx.notify();
    }

    pub(crate) fn restart_engine_for_extensions(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_extensions_for_active_profile();
        self.shutdown_all_views(window, cx);
        self.extensions_manager.clear_restart_required();
        let page = self.controller.active_page();
        self.navigate_to(page, window, cx);
        self.show_toast("Engine relaunched with updated extensions", window, cx);
        cx.notify();
    }

    pub(crate) fn activate_pinned_extension(
        &mut self,
        _id: &str,
        popup_url: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(url) = popup_url
            && let Some(page) = Page::resolve(url)
        {
            self.navigate_to(page, window, cx);
            return;
        }
        self.open_right_panel_tab(PanelTab::About, window, cx);
    }

    pub(crate) fn apply_broker_ui_effects(
        &mut self,
        fx: BrokerUiEffects,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !fx.engine_effects.is_empty() {
            self.apply_engine_effects(fx.engine_effects, window, cx);
            self.sync_active_native_page(window, cx);
            self.sync_note_editor_for_active_tab(window, cx);
        }
        for cmd in fx.host_commands {
            self.send_host_command(cmd);
        }
        for vid in fx.sync_mpris_views {
            self.sync_mpris_for_view(vid);
        }
        if fx.panel_changed && self.right_panel.open {
            if self.right_panel.active_tab == PanelTab::Note {
                self.sync_note_editor_for_active_tab(window, cx);
            } else if self.right_panel.active_tab == PanelTab::Agent {
                self.ensure_agent_started_if_active(window, cx);
            }
        }
        if fx.save_session {
            self.controller.save_session_snapshot();
        }
        if let Some(scope) = fx.open_archive_scope {
            self.open_archive_at_scope(scope, window, cx);
        }
        if let Some(msg) = fx.toast {
            self.show_toast(msg, window, cx);
        }
    }

    pub(crate) fn handle_mpris_command(
        &mut self,
        cmd: MprisCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd {
            MprisCommand::Raise => {
                window.activate_window();
            }
            MprisCommand::Quit => {
                self.quit_window(window, cx);
            }
            MprisCommand::Play { tab_id } => {
                if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
                    let cmd = self.controller.set_view_muted(vid, false);
                    self.send_host_command(cmd);
                    self.sync_mpris_for_view(vid);
                    cx.notify();
                }
            }
            MprisCommand::Pause { tab_id } | MprisCommand::Stop { tab_id } => {
                if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
                    let cmd = self.controller.set_view_muted(vid, true);
                    self.send_host_command(cmd);
                    self.sync_mpris_for_view(vid);
                    cx.notify();
                }
            }
            MprisCommand::PlayPause { tab_id } => {
                if let Some(vid) = self.controller.tab(tab_id).and_then(|t| t.view_id) {
                    self.toggle_view_mute(vid, cx);
                }
            }
            MprisCommand::Next { tab_id } | MprisCommand::Previous { tab_id } => {
                self.activate_tab_by_id(tab_id, window, cx);
            }
        }
    }

    pub(crate) fn sync_mpris_for_view(&self, view_id: ViewId) {
        self.mpris.sync_view(&self.controller, view_id);
    }

    pub(crate) fn remove_mpris_for_view(&self, view_id: ViewId) {
        if let Some(tab) = self.controller.state().tab_by_view(view_id) {
            self.mpris.remove_tab(tab.id);
        }
    }

    pub(crate) fn clear_all_mpris(&self) {
        self.mpris.clear_all();
    }

    pub(crate) fn schedule_download_pill_expiry(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let linger_secs = self.config_manager.config().downloads.pill_linger_secs;
        let wait = Duration::from_secs(linger_secs) + Duration::from_millis(60);
        self.download_pill_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |_, cx| {
                cx.notify();
            });
        }));
    }
}
