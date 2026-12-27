//! External Agent Sessions, Human Supervision & Trust Surfaces (Phases 10–11).
//!
//! Implements the four browser-owned human trust surfaces (`docs/cli.md`, `docs/plan.md`):
//! 1. **Local Pairing / Scoped Grant Consent Modal** (`TrustModal::PairingConsent`):
//!    shows requesting client, scope, and origin with explicit Approve / Deny actions.
//! 2. **Lend This Tab Modal** (`TrustModal::LendTab`): previews the exact redacted text
//!    shared with an external client, shows what was stripped (passwords, cookies, tokens),
//!    and lets the human choose **One-shot** vs **10-minute live loan**.
//! 3. **Private Hand-off Modal** (`TrustModal::PrivateHandoff`): suspends all external
//!    commands, streams, and capture during login / 2FA / payment, with explicit
//!    **Resume**, **Take Over**, and **Disconnect** controls.
//! 4. **Connected Tab Supervision Banner** (`render_connected_tab_banner`): compact 30 px
//!    bar above the page ONLY when an external agent is attached to the active tab
//!    (`▸ Working`, `⏸ Waiting`, `◈ You`, `● Problem`) with Watch / Take Over / Hand Back /
//!    Private Step / Disconnect controls.
//!
//! Also hosts [`BarChipPublisher`], wrapping `omasium_omarchy::BarChipStateMachine` and
//! publishing atomic `0600` JSON snapshots to `$XDG_RUNTIME_DIR/omasium/bar-chip.json`
//! for Hyprland / Quickshell Omarchy desktop bar integration (`BarChipState::Hidden`
//! during ordinary browsing with 0 attached external sessions).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use gpui::{Context, FocusHandle, FontWeight, MouseButton, Role, div, prelude::*, px, rgb};
use omasium_core::TabId;
use omasium_omarchy::{
    BarChipState, BarChipStateMachine, SessionActivityState, SupervisedSessionEntry, WaitingReason,
};

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg};

/// Loan duration policy offered in the **Lend this tab** trust modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoanDuration {
    /// Single redacted snapshot read; expires immediately after the client reads once.
    OneShot,
    /// Bounded 10-minute read-only loan (strictly revocable at any instant).
    TenMinutes,
}

impl LoanDuration {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::OneShot => "One-shot read",
            Self::TenMinutes => "10-minute live loan",
        }
    }

    #[must_use]
    pub const fn ttl_secs(self) -> u64 {
        match self {
            Self::OneShot => 0,
            Self::TenMinutes => 600,
        }
    }
}

/// Distinct permission scope for a human-approved external agent grant.
///
/// Browsing access and rail organization access are strictly separated: approving
/// one NEVER grants the other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GrantScope {
    /// Ordinary browsing access (read/click/type/manage tabs).
    #[default]
    Browse,
    /// Metadata-only tab & rail folder organization (no page content, cookies, notes, vault, or Private tabs).
    Organize,
}

impl GrantScope {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Browse => "browse",
            Self::Organize => "organize",
        }
    }
}

/// Active browser-owned Trust / Supervision modal sheet (Tier 2 Escape stack).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustModalState {
    PairingConsent {
        decision_id: String,
        client_label: String,
        requested_action: String,
        origin: String,
        reason: String,
        grant_scope: GrantScope,
    },
    LendTab {
        tab_id: TabId,
        client_label: String,
        title: String,
        origin: String,
        redacted_preview: String,
        redacted_full: String,
        redacted_categories: Vec<String>,
        duration: LoanDuration,
    },
    PrivateHandoff {
        session_id: String,
        client_label: String,
        origin: String,
        reason: WaitingReason,
        resume_countdown_secs: Option<u8>,
    },
    /// Explicit one-shot, region-limited, in-memory `<canvas>` view consent
    /// (zero disk output, zero recording, auto-revoked on navigation/origin change).
    CanvasViewConsent {
        decision_id: String,
        client_label: String,
        tab_id: TabId,
        origin: String,
        canvas_node_id: String,
        region_width: u32,
        region_height: u32,
        reason: String,
    },
    /// Explicit one-file user-picker grant bound to tab, origin, `<input type="file">`,
    /// and the single regular file selected by the human (displaying filename & size).
    FilePickerConsent {
        decision_id: String,
        client_label: String,
        tab_id: TabId,
        origin: String,
        element_node_id: String,
        input_label: String,
        accept_hint: String,
        reason: String,
        chosen_file_name: Option<String>,
        chosen_size_bytes: Option<u64>,
    },
}

/// Format a byte count into a human-readable file size with exact byte count.
#[must_use]
pub fn format_human_file_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB ({bytes} bytes)", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB ({bytes} bytes)", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB ({bytes} bytes)", b / KIB)
    } else {
        format!("{bytes} bytes")
    }
}

/// Live external agent session attached to a specific tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectedAgentSession {
    pub session_id: String,
    pub client_label: String,
    pub tab_id: TabId,
    pub origin: String,
    pub state: SessionActivityState,
    pub loan_preview: Option<String>,
    pub loan_duration: Option<LoanDuration>,
}

/// Coordinates active supervised agent sessions, in-chrome trust modals, and the
/// atomic Hyprland / Quickshell Omarchy bar chip JSON publisher.
pub struct SupervisionManager {
    sessions: BTreeMap<String, ConnectedAgentSession>,
    pub active_modal: Option<TrustModalState>,
    bar_machine: BarChipStateMachine,
    bar_chip_path: PathBuf,
    next_seq: u64,
}

impl SupervisionManager {
    #[must_use]
    pub fn new() -> Self {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        Self::with_bar_chip_path(runtime.join("omasium").join("bar-chip.json"))
    }

    #[must_use]
    pub fn with_bar_chip_path(bar_chip_path: PathBuf) -> Self {
        let mgr = Self {
            sessions: BTreeMap::new(),
            active_modal: None,
            bar_machine: BarChipStateMachine::new(),
            bar_chip_path,
            next_seq: 1,
        };
        mgr.publish_bar_chip();
        mgr
    }

    /// True whenever a Private Hand-off modal is open OR the active tab is under human takeover,
    /// suspending outside agent commands and capture (`docs/cli.md`).
    #[must_use]
    pub fn is_private_step_active(&self) -> bool {
        matches!(
            self.active_modal,
            Some(TrustModalState::PrivateHandoff { .. })
        ) || self.sessions.values().any(|s| {
            matches!(
                s.state,
                SessionActivityState::Waiting {
                    reason: WaitingReason::PrivateHandoff
                        | WaitingReason::TwoFactor
                        | WaitingReason::Passkey
                        | WaitingReason::Payment,
                    ..
                }
            )
        })
    }

    /// Look up an active connected external session attached to `tab_id`.
    #[must_use]
    pub fn session_for_tab(&self, tab_id: TabId) -> Option<&ConnectedAgentSession> {
        self.sessions.values().find(|s| s.tab_id == tab_id)
    }

    /// Return all connected external agent sessions.
    #[must_use]
    pub fn sessions(&self) -> Vec<&ConnectedAgentSession> {
        self.sessions.values().collect()
    }

    /// Current typed [`BarChipState`] (strictly `Hidden` when 0 sessions exist).
    #[must_use]
    pub fn bar_chip_state(&self) -> BarChipState {
        self.bar_machine.state()
    }

    /// Open a **Pairing / Grant Consent** modal and record a `Waiting` session.
    #[cfg(test)]
    pub fn request_grant_modal(
        &mut self,
        tab_id: TabId,
        client_label: impl Into<String>,
        requested_action: impl Into<String>,
        origin: impl Into<String>,
        reason: impl Into<String>,
    ) -> String {
        self.request_scoped_grant_modal(
            tab_id,
            client_label,
            requested_action,
            origin,
            reason,
            GrantScope::Browse,
        )
    }

    /// Open a **Pairing / Grant Consent** modal with an explicit [`GrantScope`].
    pub fn request_scoped_grant_modal(
        &mut self,
        tab_id: TabId,
        client_label: impl Into<String>,
        requested_action: impl Into<String>,
        origin: impl Into<String>,
        reason: impl Into<String>,
        grant_scope: GrantScope,
    ) -> String {
        let id = format!("dec-{}", self.next_seq);
        self.next_seq += 1;
        let client = client_label.into();
        let action = requested_action.into();
        let orig = origin.into();
        let rsn = reason.into();

        self.active_modal = Some(TrustModalState::PairingConsent {
            decision_id: id.clone(),
            client_label: client.clone(),
            requested_action: action.clone(),
            origin: orig.clone(),
            reason: rsn.clone(),
            grant_scope,
        });
        let session_id = format!("sess-{id}");
        let waiting_summary = match grant_scope {
            GrantScope::Browse => format!("Requesting `{action}`"),
            GrantScope::Organize => format!("Organize tabs and folders (`{action}`)"),
        };
        self.upsert_session(ConnectedAgentSession {
            session_id,
            client_label: client,
            tab_id,
            origin: orig,
            state: SessionActivityState::Waiting {
                reason: WaitingReason::ActionApproval,
                summary: waiting_summary,
                decision_id: Some(id.clone()),
            },
            loan_preview: None,
            loan_duration: None,
        });
        id
    }

    /// Open an explicit, region-limited, in-memory `<canvas>` view consent modal.
    #[allow(clippy::too_many_arguments)]
    pub fn request_canvas_view_modal(
        &mut self,
        tab_id: TabId,
        client_label: impl Into<String>,
        origin: impl Into<String>,
        canvas_node_id: impl Into<String>,
        region_width: u32,
        region_height: u32,
        reason: impl Into<String>,
    ) -> String {
        let id = format!("canvas-{}", self.next_seq);
        self.next_seq += 1;
        let client = client_label.into();
        let orig = origin.into();
        let node = canvas_node_id.into();
        let rsn = reason.into();
        self.active_modal = Some(TrustModalState::CanvasViewConsent {
            decision_id: id.clone(),
            client_label: client.clone(),
            tab_id,
            origin: orig.clone(),
            canvas_node_id: node,
            region_width,
            region_height,
            reason: rsn,
        });
        let session_id = format!("sess-{id}");
        self.upsert_session(ConnectedAgentSession {
            session_id,
            client_label: client,
            tab_id,
            origin: orig,
            state: SessionActivityState::Waiting {
                reason: WaitingReason::ActionApproval,
                summary: format!("Requesting {region_width}×{region_height} canvas view"),
                decision_id: Some(id.clone()),
            },
            loan_preview: None,
            loan_duration: None,
        });
        id
    }

    /// Open a one-file user-picker consent modal bound to a specific `<input type="file">`.
    #[allow(clippy::too_many_arguments)]
    pub fn request_file_picker_modal(
        &mut self,
        tab_id: TabId,
        client_label: impl Into<String>,
        origin: impl Into<String>,
        element_node_id: impl Into<String>,
        input_label: impl Into<String>,
        accept_hint: impl Into<String>,
        reason: impl Into<String>,
    ) -> String {
        let id = format!("file-{}", self.next_seq);
        self.next_seq += 1;
        let client = client_label.into();
        let orig = origin.into();
        let node = element_node_id.into();
        let lbl = input_label.into();
        let acc = accept_hint.into();
        let rsn = reason.into();
        self.active_modal = Some(TrustModalState::FilePickerConsent {
            decision_id: id.clone(),
            client_label: client.clone(),
            tab_id,
            origin: orig.clone(),
            element_node_id: node,
            input_label: lbl,
            accept_hint: acc,
            reason: rsn,
            chosen_file_name: None,
            chosen_size_bytes: None,
        });
        let session_id = format!("sess-{id}");
        self.upsert_session(ConnectedAgentSession {
            session_id,
            client_label: client,
            tab_id,
            origin: orig,
            state: SessionActivityState::Waiting {
                reason: WaitingReason::ActionApproval,
                summary: "Choose one file to attach".to_owned(),
                decision_id: Some(id.clone()),
            },
            loan_preview: None,
            loan_duration: None,
        });
        id
    }

    /// Update the active `FilePickerConsent` modal with the human-chosen filename and size.
    pub fn set_file_picker_choice(
        &mut self,
        decision_id: &str,
        file_name: String,
        size_bytes: u64,
    ) {
        if let Some(TrustModalState::FilePickerConsent {
            decision_id: active_id,
            chosen_file_name,
            chosen_size_bytes,
            ..
        }) = &mut self.active_modal
            && active_id == decision_id
        {
            *chosen_file_name = Some(file_name);
            *chosen_size_bytes = Some(size_bytes);
        }
    }

    /// Open the **Lend this tab** modal with automatic full-document credential/secret redaction.
    pub fn open_lend_tab_modal(
        &mut self,
        tab_id: TabId,
        client_label: impl Into<String>,
        title: impl Into<String>,
        origin: impl Into<String>,
        raw_text: &str,
    ) {
        let redacted = redact_loan_text(raw_text);
        self.active_modal = Some(TrustModalState::LendTab {
            tab_id,
            client_label: client_label.into(),
            title: title.into(),
            origin: origin.into(),
            redacted_preview: redacted.modal_preview,
            redacted_full: redacted.full_text,
            redacted_categories: redacted.categories,
            duration: LoanDuration::OneShot,
        });
    }

    /// Refresh the open `LendTab` modal with freshly extracted live visible page text.
    pub fn update_lend_tab_preview(&mut self, tab_id: TabId, raw_text: &str) {
        if let Some(TrustModalState::LendTab {
            tab_id: active_tid,
            redacted_preview,
            redacted_full,
            redacted_categories,
            ..
        }) = &mut self.active_modal
            && *active_tid == tab_id
        {
            let redacted = redact_loan_text(raw_text);
            *redacted_preview = redacted.modal_preview;
            *redacted_full = redacted.full_text;
            *redacted_categories = redacted.categories;
        }
    }

    /// Toggle `OneShot` vs `TenMinutes` duration inside the open `LendTab` modal.
    pub fn set_lend_duration(&mut self, duration: LoanDuration) {
        if let Some(TrustModalState::LendTab {
            duration: ref mut d,
            ..
        }) = self.active_modal
        {
            *d = duration;
        }
    }

    /// Confirm an open `PairingConsent` or `LendTab` modal, activating the supervised session.
    pub fn approve_active_modal(&mut self) -> Option<ConnectedAgentSession> {
        let modal = self.active_modal.take()?;
        match modal {
            TrustModalState::PairingConsent {
                decision_id,
                client_label,
                requested_action,
                origin,
                grant_scope,
                ..
            } => {
                let session_id = format!("sess-{decision_id}");
                let tab_id = self
                    .sessions
                    .get(&session_id)
                    .map(|s| s.tab_id)
                    .unwrap_or_else(|| TabId::from_ulid(omasium_core::Ulid::from_u128(1)));
                let summary = match grant_scope {
                    GrantScope::Browse => format!("Approved `{requested_action}`"),
                    GrantScope::Organize => "Organize tabs and folders".to_owned(),
                };
                let sess = ConnectedAgentSession {
                    session_id,
                    client_label,
                    tab_id,
                    origin,
                    state: SessionActivityState::Working { summary },
                    loan_preview: None,
                    loan_duration: None,
                };
                self.upsert_session(sess.clone());
                Some(sess)
            }
            TrustModalState::LendTab {
                tab_id,
                client_label,
                origin,
                redacted_full,
                duration,
                ..
            } => {
                let session_id = format!("loan-{}", self.next_seq);
                self.next_seq += 1;
                let sess = ConnectedAgentSession {
                    session_id,
                    client_label,
                    tab_id,
                    origin,
                    state: SessionActivityState::Working {
                        summary: format!("Read-only loan ({})", duration.label()),
                    },
                    loan_preview: Some(redacted_full),
                    loan_duration: Some(duration),
                };
                self.upsert_session(sess.clone());
                Some(sess)
            }
            TrustModalState::PrivateHandoff { session_id, .. } => {
                self.resume_from_private_handoff(&session_id)
            }
            TrustModalState::CanvasViewConsent {
                decision_id,
                client_label,
                tab_id,
                origin,
                region_width,
                region_height,
                ..
            } => {
                let session_id = format!("sess-{decision_id}");
                let sess = ConnectedAgentSession {
                    session_id,
                    client_label,
                    tab_id,
                    origin,
                    state: SessionActivityState::Working {
                        summary: format!(
                            "One-shot {region_width}×{region_height} canvas view (in-memory only)"
                        ),
                    },
                    loan_preview: None,
                    loan_duration: None,
                };
                self.upsert_session(sess.clone());
                Some(sess)
            }
            TrustModalState::FilePickerConsent {
                decision_id,
                client_label,
                tab_id,
                origin,
                chosen_file_name,
                ..
            } => {
                let session_id = format!("sess-{decision_id}");
                let fname = chosen_file_name.unwrap_or_else(|| "file".to_owned());
                let sess = ConnectedAgentSession {
                    session_id,
                    client_label,
                    tab_id,
                    origin,
                    state: SessionActivityState::Working {
                        summary: format!("One-file attach grant ({fname})"),
                    },
                    loan_preview: None,
                    loan_duration: None,
                };
                self.upsert_session(sess.clone());
                Some(sess)
            }
        }
    }

    /// Deny / cancel the active trust modal cleanly (revoking any pending unapproved session).
    pub fn deny_active_modal(&mut self) {
        if let Some(modal) = self.active_modal.take() {
            match modal {
                TrustModalState::PairingConsent { decision_id, .. }
                | TrustModalState::CanvasViewConsent { decision_id, .. }
                | TrustModalState::FilePickerConsent { decision_id, .. } => {
                    let sid = format!("sess-{decision_id}");
                    self.disconnect_session(&sid);
                }
                TrustModalState::PrivateHandoff { session_id, .. } => {
                    self.take_over_session(&session_id);
                }
                TrustModalState::LendTab { .. } => {}
            }
        }
    }

    /// Enter a **Private Hand-off** on `tab_id` (suspends external agent control & capture).
    pub fn enter_private_handoff(
        &mut self,
        tab_id: TabId,
        origin: impl Into<String>,
        reason: WaitingReason,
    ) -> String {
        let orig = origin.into();
        let (session_id, client_label, loan_preview, loan_duration) =
            if let Some(existing) = self.session_for_tab(tab_id) {
                (
                    existing.session_id.clone(),
                    existing.client_label.clone(),
                    existing.loan_preview.clone(),
                    existing.loan_duration,
                )
            } else {
                let sid = format!("sess-{}", self.next_seq);
                self.next_seq += 1;
                (sid, "External Agent".to_owned(), None, None)
            };

        self.upsert_session(ConnectedAgentSession {
            session_id: session_id.clone(),
            client_label: client_label.clone(),
            tab_id,
            origin: orig.clone(),
            state: SessionActivityState::Waiting {
                reason,
                summary: format!("Private hand-off ({})", reason.display_label()),
                decision_id: None,
            },
            loan_preview,
            loan_duration,
        });

        self.active_modal = Some(TrustModalState::PrivateHandoff {
            session_id: session_id.clone(),
            client_label,
            origin: orig,
            reason,
            resume_countdown_secs: None,
        });
        session_id
    }

    /// Resume a suspended session from Private Hand-off back to `Working`.
    pub fn resume_from_private_handoff(
        &mut self,
        session_id: &str,
    ) -> Option<ConnectedAgentSession> {
        if matches!(
            self.active_modal,
            Some(TrustModalState::PrivateHandoff {
                session_id: ref sid,
                ..
            }) if sid == session_id
        ) {
            self.active_modal = None;
        }
        let updated = if let Some(sess) = self.sessions.get_mut(session_id) {
            sess.state = SessionActivityState::Working {
                summary: "Resumed after private step".to_owned(),
            };
            Some(sess.clone())
        } else {
            None
        };
        if let Some(ref s) = updated {
            self.sync_bar_entry(s);
            self.publish_bar_chip();
        }
        updated
    }

    /// Human owner immediately takes over control (`◈ You`, excluded from `waiting` count).
    pub fn take_over_session(&mut self, session_id: &str) {
        if matches!(
            self.active_modal,
            Some(TrustModalState::PrivateHandoff {
                session_id: ref sid,
                ..
            }) if sid == session_id
        ) {
            self.active_modal = None;
        }
        let updated = if let Some(sess) = self.sessions.get_mut(session_id) {
            sess.state = SessionActivityState::HumanTakeover {
                summary: "You have control".to_owned(),
            };
            Some(sess.clone())
        } else {
            None
        };
        if let Some(s) = updated {
            self.sync_bar_entry(&s);
            self.publish_bar_chip();
        }
    }

    /// Hand control back from human (`◈ You`) to the connected agent (`▸ Working`).
    pub fn hand_back_session(&mut self, session_id: &str) {
        let updated = if let Some(sess) = self.sessions.get_mut(session_id) {
            sess.state = SessionActivityState::Working {
                summary: "Agent active".to_owned(),
            };
            Some(sess.clone())
        } else {
            None
        };
        if let Some(s) = updated {
            self.sync_bar_entry(&s);
            self.publish_bar_chip();
        }
    }

    /// Immediately disconnect and revoke `session_id` (0 sessions -> bar chip becomes `Hidden`).
    pub fn disconnect_session(&mut self, session_id: &str) {
        self.sessions.remove(session_id);
        self.bar_machine.remove_session(session_id);
        if matches!(
            self.active_modal,
            Some(TrustModalState::PrivateHandoff {
                session_id: ref sid,
                ..
            }) if sid == session_id
        ) {
            self.active_modal = None;
        }
        self.publish_bar_chip();
    }

    /// Revoke all connected external agent sessions immediately.
    pub fn disconnect_all(&mut self) {
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        for id in ids {
            self.bar_machine.remove_session(&id);
        }
        self.sessions.clear();
        self.active_modal = None;
        self.publish_bar_chip();
    }

    /// Read the active loan preview attached to `tab_id` (`loan.read`), consuming `OneShot` loans.
    pub fn consume_loan_for_tab(
        &mut self,
        tab_id: TabId,
    ) -> Option<(String, String, LoanDuration)> {
        let found = self.sessions.values().find_map(|s| {
            if s.tab_id == tab_id {
                let preview = s.loan_preview.clone()?;
                let dur = s.loan_duration.unwrap_or(LoanDuration::OneShot);
                Some((s.session_id.clone(), preview, dur))
            } else {
                None
            }
        })?;
        if found.2 == LoanDuration::OneShot {
            self.disconnect_session(&found.0);
        }
        Some(found)
    }

    pub(crate) fn upsert_session(&mut self, sess: ConnectedAgentSession) {
        self.sync_bar_entry(&sess);
        self.sessions.insert(sess.session_id.clone(), sess);
        self.publish_bar_chip();
    }

    fn sync_bar_entry(&mut self, sess: &ConnectedAgentSession) {
        self.bar_machine.upsert_session(SupervisedSessionEntry {
            session_id: sess.session_id.clone(),
            client_label: sess.client_label.clone(),
            machine: "local".to_owned(),
            workspace_name: None,
            origin: sess.origin.clone(),
            tab_id: Some(sess.tab_id),
            window_id: None,
            state: sess.state.clone(),
        });
    }

    fn publish_bar_chip(&self) {
        let state = self.bar_machine.state();
        let Some(parent) = self.bar_chip_path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let Ok(wire) = serde_json::to_vec_pretty(&state) else {
            return;
        };
        let tmp = self.bar_chip_path.with_extension("json.tmp");
        if fs::write(&tmp, wire).is_ok() {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(&tmp, &self.bar_chip_path);
        }
    }
}

impl Default for SupervisionManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Structured result of scanning and redacting a full page's visible text before lending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedactedLoanText {
    /// Bounded full redacted payload (up to 8 KiB) returned by `loan.read`.
    pub full_text: String,
    /// Concise modal preview snippet (up to 480 chars) shown in the **Lend this tab** dialog.
    pub modal_preview: String,
    /// Categories of data stripped across the entire scanned page.
    pub categories: Vec<String>,
    /// Number of lines containing inline secrets/tokens redacted across the full page.
    pub redacted_line_count: usize,
}

fn line_contains_sensitive_secret(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("bearer ")
        || lower.contains("omap_")
        || lower.contains("omag_")
        || lower.contains("omal_")
        || lower.contains("sk-")
        || lower.contains("ghp_")
        || lower.contains("github_pat_")
        || lower.contains("password=")
        || lower.contains("passwd=")
        || lower.contains("cookie:")
        || lower.contains("set-cookie:")
        || lower.contains("authorization:")
        || lower.contains("api_key=")
        || lower.contains("apikey=")
        || lower.contains("secret=")
}

fn truncate_utf8_with_ellipsis(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = text[..cut].to_owned();
    out.push('…');
    out
}

/// Automatically scan the full page text (bounded at 2,000 lines / 64 KiB) and redact sensitive
/// tokens, passwords, and cookie strings before lending text to an external agent (`docs/cli.md`).
#[must_use]
pub fn redact_loan_text(raw: &str) -> RedactedLoanText {
    const MAX_SCAN_LINES: usize = 2_000;
    const MAX_SCAN_BYTES: usize = 65_536;
    const MAX_FULL_LOAN_BYTES: usize = 8_192;
    const MAX_MODAL_PREVIEW_BYTES: usize = 480;

    let mut categories = vec![
        "Cookies & session storage".to_owned(),
        "Password & hidden inputs".to_owned(),
    ];
    let mut out_lines = Vec::new();
    let mut redacted_line_count = 0usize;
    let mut scanned_bytes = 0usize;

    for line in raw.lines().take(MAX_SCAN_LINES) {
        scanned_bytes = scanned_bytes.saturating_add(line.len().saturating_add(1));
        if scanned_bytes > MAX_SCAN_BYTES {
            break;
        }
        if line_contains_sensitive_secret(line) {
            redacted_line_count += 1;
            out_lines.push("[REDACTED CREDENTIAL / TOKEN LINE]".to_owned());
        } else {
            out_lines.push(line.to_owned());
        }
    }
    if redacted_line_count > 0 {
        categories.push(format!(
            "Detected inline bearer/API tokens ({redacted_line_count})"
        ));
    }
    let joined = out_lines.join("\n").trim().to_owned();
    if joined.is_empty() {
        let placeholder =
            "(Visible article text & headings only — form fields & cookies excluded)".to_owned();
        return RedactedLoanText {
            full_text: placeholder.clone(),
            modal_preview: placeholder,
            categories,
            redacted_line_count,
        };
    }

    let full_text = truncate_utf8_with_ellipsis(&joined, MAX_FULL_LOAN_BYTES);
    let mut modal_preview = truncate_utf8_with_ellipsis(&joined, MAX_MODAL_PREVIEW_BYTES);
    if redacted_line_count > 0 && !modal_preview.contains("[REDACTED CREDENTIAL / TOKEN LINE]") {
        modal_preview.push_str(&format!(
            "\n… [{redacted_line_count} credential/token line(s) redacted across page]"
        ));
    }

    RedactedLoanText {
        full_text,
        modal_preview,
        categories,
        redacted_line_count,
    }
}

#[cfg(test)]
#[must_use]
pub fn redact_loan_preview(raw: &str) -> (String, Vec<String>) {
    let r = redact_loan_text(raw);
    (r.modal_preview, r.categories)
}

/// Compact `30 px` Omarchy-themed Connected Tab Supervision Banner (`Watch / Take Over / Hand Back / Private Step / Disconnect`).
pub fn render_connected_tab_banner(
    session: &ConnectedAgentSession,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let hover_bg = theme.hover_fill();
    let sid_take = session.session_id.clone();
    let sid_hand = session.session_id.clone();
    let sid_priv = session.tab_id;
    let sid_disc = session.session_id.clone();
    let orig_priv = session.origin.clone();

    let is_human_control = matches!(session.state, SessionActivityState::HumanTakeover { .. });
    let is_waiting = matches!(session.state, SessionActivityState::Waiting { .. });
    let accent_col = if is_human_control {
        theme.accent
    } else if is_waiting {
        theme.warning
    } else {
        theme.foreground
    };

    div()
        .id("connected-agent-banner")
        .flex_none()
        .h(px(30.))
        .w_full()
        .px(px(10.))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(if is_waiting {
            theme.warning
        } else {
            theme.border
        }))
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            div()
                .flex_none()
                .px(px(6.))
                .py(px(2.))
                .rounded(px(4.))
                .bg(rgb(theme.selection))
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(accent_col))
                .child(format!(
                    "{} {}",
                    session.state.glyph(),
                    session.state.state_label()
                )),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(theme.text_meta()))
                .text_color(rgb(theme.foreground))
                .child(format!(
                    "{} · {}",
                    session.client_label,
                    session.state.summary()
                )),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(4.))
                .when(!is_human_control, |row| {
                    row.child(
                        div()
                            .id("agent-banner-take-over")
                            .role(Role::Button)
                            .cursor_pointer()
                            .h(px(22.))
                            .px(px(8.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(rgb(theme.border))
                            .bg(rgb(theme.selection))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .flex()
                            .items_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.foreground))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.take_over_agent_session(sid_take.clone(), window, cx);
                            }))
                            .child("Take Over"),
                    )
                })
                .when(is_human_control, |row| {
                    row.child(
                        div()
                            .id("agent-banner-hand-back")
                            .role(Role::Button)
                            .cursor_pointer()
                            .h(px(22.))
                            .px(px(8.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(rgb(theme.accent))
                            .bg(rgb(theme.selection))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .flex()
                            .items_center()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.accent))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.hand_back_agent_session(sid_hand.clone(), window, cx);
                            }))
                            .child("Hand Back"),
                    )
                })
                .child(
                    div()
                        .id("agent-banner-private-step")
                        .role(Role::Button)
                        .cursor_pointer()
                        .h(px(22.))
                        .px(px(8.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .flex()
                        .items_center()
                        .text_size(px(11.))
                        .text_color(rgb(theme.muted))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.enter_private_handoff_modal(
                                sid_priv,
                                orig_priv.clone(),
                                WaitingReason::PrivateHandoff,
                                window,
                                cx,
                            );
                        }))
                        .child("Private Step"),
                )
                .child(
                    div()
                        .id("agent-banner-disconnect")
                        .role(Role::Button)
                        .cursor_pointer()
                        .h(px(22.))
                        .px(px(8.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .flex()
                        .items_center()
                        .text_size(px(11.))
                        .text_color(rgb(theme.danger))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.disconnect_agent_session(sid_disc.clone(), window, cx);
                        }))
                        .child("Disconnect"),
                ),
        )
}

/// Omarchy-themed GPUI Trust Surface modal (`PairingConsent` / `LendTab` / `PrivateHandoff`).
pub fn render_trust_modal(
    modal: &TrustModalState,
    remember: Option<String>,
    focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let hover_bg = theme.hover_fill();
    let card = match modal {
        TrustModalState::PairingConsent {
            client_label,
            requested_action,
            origin,
            reason,
            grant_scope,
            ..
        } => {
            let is_organize = *grant_scope == GrantScope::Organize;
            let header_icon = if is_organize {
                Icon::Folder
            } else {
                Icon::Lock
            };
            let header_title = if is_organize {
                "Organize tabs and folders"
            } else {
                "Approve external agent access"
            };
            let subtitle = if is_organize {
                format!(
                    "{client_label} is requesting permission to organize tabs and folders (`{requested_action}`) in {origin}."
                )
            } else {
                format!("{client_label} is requesting `{requested_action}` on {origin}.")
            };
            let fallback_body = if is_organize {
                "This connection may inspect tab metadata and organize ordinary tabs and rail folders in the current profile."
            } else {
                "This connection may read, type, click and manage ordinary tabs in the current profile."
            };
            let protection_note = if is_organize {
                "Page content, cookies, Private tabs, notes, vault and passkeys stay protected. Disconnect to revoke access."
            } else {
                "Private tabs, notes, vault and passkeys stay protected. Disconnect to revoke access."
            };
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(icon_svg(header_icon, 16., theme.accent))
                        .child(
                            div()
                                .text_size(px(theme.text_title()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child(header_title),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.text_ui()))
                        .text_color(rgb(theme.muted))
                        .child(subtitle),
                )
                .when(!reason.trim().is_empty(), |col| {
                    col.child(
                        div()
                            .p(px(10.))
                            .rounded(px(6.))
                            .bg(rgb(theme.field))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.foreground))
                            .child(reason.clone()),
                    )
                })
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(remember.clone().unwrap_or_else(|| fallback_body.into())),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(protection_note),
                )
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("trust-modal-deny")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(12.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.deny_trust_modal(window, cx);
                                }))
                                .child("Deny (Esc)"),
                        )
                        .child(
                            div()
                                .id("trust-modal-approve")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(12.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.accent))
                                .bg(rgb(theme.selection))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.approve_trust_modal(window, cx);
                                }))
                                .child("Approve session"),
                        )
                        .when(remember.is_some(), |row| {
                            row.child(
                                div()
                                    .id("trust-modal-remember")
                                    .role(Role::Button)
                                    .aria_label("Always allow")
                                    .cursor_pointer()
                                    .h(px(28.))
                                    .px(px(10.))
                                    .rounded(px(6.))
                                    .bg(rgb(theme.accent))
                                    .text_color(rgb(theme.background))
                                    .text_size(px(theme.text_meta()))
                                    .font_weight(FontWeight::MEDIUM)
                                    .flex()
                                    .items_center()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.remember_agent(window, cx)
                                    }))
                                    .child("Always allow · Alt+A"),
                            )
                        }),
                )
        }

        TrustModalState::LendTab {
            client_label,
            title,
            origin,
            redacted_preview,
            redacted_categories,
            duration,
            ..
        } => {
            let is_one_shot = *duration == LoanDuration::OneShot;
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(icon_svg(Icon::ExternalLink, 16., theme.accent))
                        .child(
                            div()
                                .text_size(px(theme.text_title()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child("Lend this tab (read-only)"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(format!(
                            "Share redacted text from \"{title}\" ({origin}) with {client_label}. No clicks, typing, or cookies."
                        )),
                )
                .child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(11.5))
                        .text_color(rgb(theme.foreground))
                        .child(redacted_preview.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .children(redacted_categories.iter().map(|cat| {
                            div()
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(rgb(theme.field))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .text_size(px(10.5))
                                .text_color(rgb(theme.muted))
                                .child(format!("Redacted: {cat}"))
                        })),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("lend-duration-oneshot")
                                .role(Role::Button)
                                .cursor_pointer()
                                .flex_1()
                                .h(px(28.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(if is_one_shot {
                                    theme.accent
                                } else {
                                    theme.hairline
                                }))
                                .bg(rgb(if is_one_shot {
                                    theme.selection
                                } else {
                                    theme.field
                                }))
                                .hover(move |s| {
                                    if is_one_shot {
                                        s
                                    } else {
                                        s.bg(rgb(hover_bg))
                                    }
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if is_one_shot {
                                    theme.foreground
                                } else {
                                    theme.muted
                                }))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_lend_modal_duration(LoanDuration::OneShot, cx);
                                }))
                                .child("One-shot read"),
                        )
                        .child(
                            div()
                                .id("lend-duration-10min")
                                .role(Role::Button)
                                .cursor_pointer()
                                .flex_1()
                                .h(px(28.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(if !is_one_shot {
                                    theme.accent
                                } else {
                                    theme.hairline
                                }))
                                .bg(rgb(if !is_one_shot {
                                    theme.selection
                                } else {
                                    theme.field
                                }))
                                .hover(move |s| {
                                    if !is_one_shot {
                                        s
                                    } else {
                                        s.bg(rgb(hover_bg))
                                    }
                                })
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(if !is_one_shot {
                                    theme.foreground
                                } else {
                                    theme.muted
                                }))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_lend_modal_duration(LoanDuration::TenMinutes, cx);
                                }))
                                .child("10-minute live loan"),
                        ),
                )
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("trust-modal-deny")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(12.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.deny_trust_modal(window, cx);
                                }))
                                .child("Cancel"),
                        )
                        .child(
                            div()
                                .id("trust-modal-approve")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(12.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.accent))
                                .bg(rgb(theme.selection))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.approve_trust_modal(window, cx);
                                }))
                                .child("Lend tab"),
                        ),
                )
        }

        TrustModalState::PrivateHandoff {
            session_id,
            client_label,
            origin,
            reason,
            ..
        } => {
            let sid_disc = session_id.clone();
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(icon_svg(Icon::Lock, 16., theme.warning))
                        .child(
                            div()
                                .text_size(px(theme.text_title()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child(format!("Private Hand-off · {}", reason.display_label())),
                        ),
                )
                .child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.warning))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.foreground))
                        .child(format!(
                            "All commands, snapshots, and streams from {client_label} are strictly suspended while you complete sensitive input on {origin}."
                        )),
                )
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("trust-handoff-revoke")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.danger))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.disconnect_agent_session(sid_disc.clone(), window, cx);
                                }))
                                .child("Revoke & Disconnect"),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("trust-modal-deny")
                                        .role(Role::Button)
                                        .cursor_pointer()
                                        .h(px(28.))
                                        .px(px(10.))
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .flex()
                                        .items_center()
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.muted))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.deny_trust_modal(window, cx);
                                        }))
                                        .child("Take Over (You)"),
                                )
                                .child(
                                    div()
                                        .id("trust-modal-approve")
                                        .role(Role::Button)
                                        .cursor_pointer()
                                        .h(px(28.))
                                        .px(px(12.))
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(rgb(theme.accent))
                                        .bg(rgb(theme.selection))
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .flex()
                                        .items_center()
                                        .text_size(px(theme.text_meta()))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.foreground))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.approve_trust_modal(window, cx);
                                        }))
                                        .child("Resume Agent"),
                                ),
                        ),
                )
        }

        TrustModalState::CanvasViewConsent {
            client_label,
            origin,
            region_width,
            region_height,
            reason,
            ..
        } => div()
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(icon_svg(Icon::Lock, 16., theme.accent))
                    .child(
                        div()
                            .text_size(px(theme.text_title()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme.foreground))
                            .child("Allow one-time canvas view"),
                    ),
            )
            .child(
                div()
                    .text_size(px(theme.text_ui()))
                    .text_color(rgb(theme.muted))
                    .child(format!(
                        "{client_label} wants to view a {region_width}×{region_height} px <canvas> region on {origin}."
                    )),
            )
            .when(!reason.trim().is_empty(), |col| {
                col.child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.foreground))
                        .child(reason.clone()),
                )
            })
            .child(
                div()
                    .p(px(10.))
                    .rounded(px(6.))
                    .bg(rgb(theme.field))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .text_size(px(theme.text_meta()))
                    .text_color(rgb(theme.muted))
                    .child("Region-limited to this <canvas> only · Single ephemeral frame · No recording · No disk output · Auto-revoked on navigation or tab switch."),
            )
            .child(
                div()
                    .pt(px(4.))
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("trust-modal-deny")
                            .role(Role::Button)
                            .cursor_pointer()
                            .h(px(28.))
                            .px(px(12.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .flex()
                            .items_center()
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.muted))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.deny_trust_modal(window, cx);
                            }))
                            .child("Deny (Esc)"),
                    )
                    .child(
                        div()
                            .id("trust-modal-approve")
                            .role(Role::Button)
                            .cursor_pointer()
                            .h(px(28.))
                            .px(px(12.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(rgb(theme.accent))
                            .bg(rgb(theme.selection))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .flex()
                            .items_center()
                            .text_size(px(theme.text_meta()))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme.foreground))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.approve_trust_modal(window, cx);
                            }))
                            .child("Allow one view"),
                    ),
            ),

        TrustModalState::FilePickerConsent {
            client_label,
            origin,
            input_label,
            accept_hint,
            reason,
            chosen_file_name,
            chosen_size_bytes,
            ..
        } => {
            let has_choice = chosen_file_name.is_some() && chosen_size_bytes.is_some();
            let chosen_summary = match (chosen_file_name, chosen_size_bytes) {
                (Some(name), Some(size)) => {
                    format!("{name} · {}", format_human_file_size(*size))
                }
                _ => "No file selected yet. Choose one local file to inspect its name and size before attaching.".to_owned(),
            };
            let target_desc = if accept_hint.trim().is_empty() {
                format!("{client_label} wants to attach one local file to \"{input_label}\" on {origin}.")
            } else {
                format!("{client_label} wants to attach one local file ({accept_hint}) to \"{input_label}\" on {origin}.")
            };
            div()
                .flex()
                .flex_col()
                .gap(px(12.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(icon_svg(Icon::Lock, 16., theme.accent))
                        .child(
                            div()
                                .text_size(px(theme.text_title()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child("Attach one local file"),
                        ),
                )
                .child(
                    div()
                        .text_size(px(theme.text_ui()))
                        .text_color(rgb(theme.muted))
                        .child(target_desc),
                )
                .when(!reason.trim().is_empty(), |col| {
                    col.child(
                        div()
                            .p(px(10.))
                            .rounded(px(6.))
                            .bg(rgb(theme.field))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .text_size(px(theme.text_meta()))
                            .text_color(rgb(theme.foreground))
                            .child(reason.clone()),
                    )
                })
                .child(
                    div()
                        .p(px(10.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(if has_choice {
                            theme.accent
                        } else {
                            theme.hairline
                        }))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(11.5))
                        .text_color(rgb(theme.foreground))
                        .child(chosen_summary),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child("Bound strictly to this tab, origin, file input, and selected file. Consumed once; full local path is never shared with the agent."),
                )
                .child(
                    div()
                        .pt(px(4.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("trust-file-pick")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.border))
                                .bg(rgb(theme.field))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.pick_file_for_trust_modal(window, cx);
                                }))
                                .child(if has_choice {
                                    "Change file…"
                                } else {
                                    "Choose file…"
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .id("trust-modal-deny")
                                        .role(Role::Button)
                                        .cursor_pointer()
                                        .h(px(28.))
                                        .px(px(12.))
                                        .rounded(px(6.))
                                        .border_1()
                                        .border_color(rgb(theme.hairline))
                                        .hover(move |s| s.bg(rgb(hover_bg)))
                                        .flex()
                                        .items_center()
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.muted))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.deny_trust_modal(window, cx);
                                        }))
                                        .child("Cancel (Esc)"),
                                )
                                .when(has_choice, |row| {
                                    row.child(
                                        div()
                                            .id("trust-modal-approve")
                                            .role(Role::Button)
                                            .cursor_pointer()
                                            .h(px(28.))
                                            .px(px(12.))
                                            .rounded(px(6.))
                                            .border_1()
                                            .border_color(rgb(theme.accent))
                                            .bg(rgb(theme.selection))
                                            .hover(move |s| s.bg(rgb(hover_bg)))
                                            .flex()
                                            .items_center()
                                            .text_size(px(theme.text_meta()))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.foreground))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.approve_trust_modal(window, cx);
                                            }))
                                            .child("Attach file"),
                                    )
                                }),
                        ),
                )
        }
    };

    div()
        .id("trust-modal-card")
        .role(Role::Dialog)
        .aria_label("External agent trust decision")
        .a11y_synthetic_children(|builder| {
            builder.parent_node().set_modal();
        })
        .track_focus(focus)
        .w(px(472.))
        .max_w(px(520.))
        .p(px(18.))
        .rounded(px(10.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .shadow(theme.card_shadow())
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
        .child(card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_chip_stays_hidden_with_zero_sessions_and_tracks_human_takeover_and_revoke() {
        let tmp = tempfile::tempdir().unwrap();
        let chip_path = tmp.path().join("bar-chip.json");
        let mut mgr = SupervisionManager::with_bar_chip_path(chip_path.clone());

        assert_eq!(mgr.bar_chip_state(), BarChipState::Hidden);
        assert!(chip_path.exists());

        let tid = TabId::from_ulid(omasium_core::Ulid::from_u128(11));
        mgr.request_grant_modal(
            tid,
            "Claude Code",
            "page.snapshot",
            "https://example.com",
            "Inspect table rows",
        );
        assert_eq!(
            mgr.bar_chip_state()
                .snapshot()
                .expect("visible")
                .counts
                .waiting,
            1
        );

        let approved = mgr.approve_active_modal().unwrap();
        let snap_work = mgr.bar_chip_state();
        let snap_work = snap_work.snapshot().expect("visible");
        assert_eq!(snap_work.counts.working, 1);
        assert_eq!(snap_work.counts.waiting, 0);

        // Take Over marks `You` and excludes from `waiting` count.
        mgr.take_over_session(&approved.session_id);
        let snap_you = mgr.bar_chip_state();
        let snap_you = snap_you.snapshot().expect("visible");
        assert_eq!(snap_you.counts.human_takeover, 1);
        assert_eq!(snap_you.counts.waiting, 0);

        // Private Hand-off suspends external clients cleanly.
        mgr.enter_private_handoff(tid, "https://example.com", WaitingReason::TwoFactor);
        assert!(mgr.is_private_step_active());

        // Disconnect returns bar chip to Hidden.
        mgr.disconnect_all();
        assert!(!mgr.is_private_step_active());
        assert_eq!(mgr.bar_chip_state(), BarChipState::Hidden);
    }

    #[test]
    fn lend_tab_redacts_tokens_and_passwords_from_preview() {
        let raw = "Header\nAuthorization: Bearer secret123\nVisible paragraph\nomap_abc123\n";
        let (preview, cats) = redact_loan_preview(raw);
        assert!(!preview.contains("secret123"));
        assert!(!preview.contains("omap_abc123"));
        assert!(preview.contains("Visible paragraph"));
        assert!(cats.iter().any(|c| c.contains("bearer/API")));
    }

    #[test]
    fn lend_tab_redacts_secrets_deep_past_line_24_and_480_bytes() {
        let mut raw = String::new();
        for i in 1..=35 {
            raw.push_str(&format!(
                "Paragraph line {i}: ordinary visible article prose on the page.\n"
            ));
        }
        raw.push_str("Authorization: Bearer deep_secret_token_9001\n");
        let r = redact_loan_text(&raw);
        assert_eq!(r.redacted_line_count, 1);
        assert!(!r.full_text.contains("deep_secret_token_9001"));
        assert!(r.full_text.contains("[REDACTED CREDENTIAL / TOKEN LINE]"));
        assert!(r.modal_preview.contains("redacted across page"));
        assert!(r.categories.iter().any(|c| c.contains("(1)")));
    }

    #[test]
    fn canvas_view_and_file_picker_consent_modals_support_size_preview_approve_and_cancel() {
        assert_eq!(format_human_file_size(512), "512 bytes");
        assert_eq!(format_human_file_size(2048), "2.0 KiB (2048 bytes)");
        assert_eq!(
            format_human_file_size(1_524_629_504),
            "1.42 GiB (1524629504 bytes)"
        );

        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = SupervisionManager::with_bar_chip_path(tmp.path().join("bar.json"));
        let tid = TabId::from_ulid(omasium_core::Ulid::from_u128(42));

        let cid = mgr.request_canvas_view_modal(
            tid,
            "mbp-agent",
            "https://kvm.example",
            "n1_canvas",
            1024,
            768,
            "Inspect boot menu",
        );
        assert!(matches!(
            mgr.active_modal,
            Some(TrustModalState::CanvasViewConsent {
                region_width: 1024,
                region_height: 768,
                ..
            })
        ));
        let approved = mgr.approve_active_modal().expect("approve canvas view");
        assert!(approved.state.summary().contains("in-memory only"));
        mgr.disconnect_session(&format!("sess-{cid}"));

        let fid = mgr.request_file_picker_modal(
            tid,
            "mbp-agent",
            "https://kvm.example",
            "n1_iso",
            "Virtual media ISO",
            ".iso",
            "Attach installer image",
        );
        mgr.set_file_picker_choice(&fid, "omarchy-mock.iso".into(), 10_485_760);
        assert!(matches!(
            &mgr.active_modal,
            Some(TrustModalState::FilePickerConsent {
                chosen_file_name: Some(name),
                chosen_size_bytes: Some(10_485_760),
                ..
            }) if name == "omarchy-mock.iso"
        ));
        mgr.deny_active_modal();
        assert!(mgr.active_modal.is_none());
        assert_eq!(mgr.bar_chip_state(), BarChipState::Hidden);
    }

    #[test]
    fn organize_grant_modal_uses_distinct_scope_and_revokes_via_disconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = SupervisionManager::with_bar_chip_path(tmp.path().join("bar-org.json"));
        let tid = TabId::from_ulid(omasium_core::Ulid::from_u128(77));

        let dec_id = mgr.request_scoped_grant_modal(
            tid,
            "local-organizer",
            "organization.snapshot",
            "Main",
            "Group open tabs into rail folders",
            GrantScope::Organize,
        );
        assert!(matches!(
            &mgr.active_modal,
            Some(TrustModalState::PairingConsent {
                decision_id,
                grant_scope: GrantScope::Organize,
                ..
            }) if decision_id == &dec_id
        ));
        let approved = mgr.approve_active_modal().expect("approve organize modal");
        assert_eq!(approved.state.summary(), "Organize tabs and folders");
        assert_eq!(mgr.sessions().len(), 1);

        mgr.disconnect_session(&approved.session_id);
        assert!(mgr.sessions().is_empty());
        assert_eq!(mgr.bar_chip_state(), BarChipState::Hidden);
    }
}
