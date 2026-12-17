//! Typed Bar Chip State Machine & Desktop Notifications Contract (`BWB-1543`).
//!
//! Defines the wire contract consumed by a small Quickshell Omarchy bar chip and
//! desktop notification bridge (`mockups/bar.html`, `docs/implementation.md` Phase 6.4,
//! `docs/plan.md` §Ownership and data flow):
//! - Completely hidden (`BarChipState::Hidden`) during ordinary browsing (0 CLI sessions).
//! - Distinguishes `working ▸`, `waiting ⏸`, `problem ●`, and human takeover `You`
//!   with redundant shape glyphs, counts, and text labels.
//! - A tab taken over by its human owner is marked `You` and excluded from the `waiting` count.
//! - Suppresses / masks all sensitive titles, client labels, workspaces, and origins when
//!   the desktop session is locked.
//! - Dismissing a desktop notification never resolves or cancels a pending request in the chip.

use crate::appearance::SupervisionRole;
use omasium_core::{TabId, WindowId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Schema version for Quickshell bar chip & notification IPC messages.
pub const BAR_CONTRACT_VERSION: u32 = 1;

/// Reason an external CLI session is waiting on a human decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingReason {
    SiteRequest,
    ActionApproval,
    PrivateHandoff,
    TwoFactor,
    Captcha,
    Payment,
    Passkey,
}

impl WaitingReason {
    /// Compact label displayed in the bar flyout (when unlocked).
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::SiteRequest => "Site request",
            Self::ActionApproval => "Action approval",
            Self::PrivateHandoff => "Private hand-off",
            Self::TwoFactor => "2FA",
            Self::Captcha => "Captcha",
            Self::Payment => "Payment",
            Self::Passkey => "Passkey",
        }
    }
}

/// Live activity state for a single supervised CLI session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionActivityState {
    Working {
        summary: String,
    },
    Waiting {
        reason: WaitingReason,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision_id: Option<String>,
    },
    Problem {
        summary: String,
    },
    /// Human owner took over control (`You`); excluded from `waiting` count.
    HumanTakeover {
        summary: String,
    },
}

impl SessionActivityState {
    /// Map this activity state to its semantic [`SupervisionRole`].
    #[must_use]
    pub const fn role(&self) -> SupervisionRole {
        match self {
            Self::Working { .. } => SupervisionRole::Working,
            Self::Waiting { .. } => SupervisionRole::Waiting,
            Self::Problem { .. } => SupervisionRole::Problem,
            Self::HumanTakeover { .. } => SupervisionRole::HumanControl,
        }
    }

    /// Shape glyph pairing with color and text so status never relies on color alone.
    #[must_use]
    pub const fn glyph(&self) -> &'static str {
        match self {
            Self::Working { .. } => "▸",
            Self::Waiting { .. } => "⏸",
            Self::Problem { .. } => "●",
            Self::HumanTakeover { .. } => "◈",
        }
    }

    /// Short badge label shown on the bar chip and flyout row.
    #[must_use]
    pub const fn state_label(&self) -> &'static str {
        match self {
            Self::Working { .. } => "Working",
            Self::Waiting { .. } => "Waiting",
            Self::Problem { .. } => "Problem",
            Self::HumanTakeover { .. } => "You",
        }
    }

    /// Human-readable summary line (only surfaced while the session is unlocked).
    #[must_use]
    pub fn summary(&self) -> &str {
        match self {
            Self::Working { summary }
            | Self::Waiting { summary, .. }
            | Self::Problem { summary }
            | Self::HumanTakeover { summary } => summary,
        }
    }

    /// Associated pending decision ID, if waiting on approval/hand-off.
    #[must_use]
    pub fn decision_id(&self) -> Option<&str> {
        match self {
            Self::Waiting { decision_id, .. } => decision_id.as_deref(),
            _ => None,
        }
    }
}

/// Snapshot of one connected external CLI session tracked by [`BarChipStateMachine`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisedSessionEntry {
    pub session_id: String,
    pub client_label: String,
    pub machine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    pub origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<TabId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<WindowId>,
    pub state: SessionActivityState,
}

/// Aggregate session counts rendered inside the Omarchy bar chip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarChipCounts {
    pub working: usize,
    pub waiting: usize,
    pub problem: usize,
    pub human_takeover: usize,
}

impl BarChipCounts {
    #[must_use]
    pub const fn total(&self) -> usize {
        self.working + self.waiting + self.problem + self.human_takeover
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// Single redundant shape + count + text segment rendered inside the bar chip.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarChipSegment {
    pub role: SupervisionRole,
    pub glyph: String,
    pub count: usize,
    pub label: String,
}

/// Single row rendered inside the Quickshell bar flyout (`mockups/bar.html`).
///
/// Links only to browser inspection / focus targets — never exposes external agent
/// prompt, model, or task execution controls.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarFlyoutItem {
    pub session_id: String,
    pub role: SupervisionRole,
    pub glyph: String,
    pub state_label: String,
    pub client_label: String,
    pub machine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    pub origin: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<TabId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<WindowId>,
    /// True when the session is locked and all identifying details have been masked.
    pub masked: bool,
}

/// Rendered payload when the Omarchy bar chip is visible (at least one supervised session).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarChipSnapshot {
    pub version: u32,
    pub locked: bool,
    pub counts: BarChipCounts,
    pub segments: Vec<BarChipSegment>,
    pub accessible_label: String,
    /// Empty when `locked == true` so lock-screen surfaces cannot display sites or titles.
    pub flyout_items: Vec<BarFlyoutItem>,
}

/// Top-level bar chip state: completely absent during ordinary browsing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "visibility", rename_all = "snake_case")]
pub enum BarChipState {
    #[default]
    Hidden,
    Visible(BarChipSnapshot),
}

impl BarChipState {
    #[must_use]
    pub const fn is_hidden(&self) -> bool {
        matches!(self, Self::Hidden)
    }

    #[must_use]
    pub const fn is_visible(&self) -> bool {
        matches!(self, Self::Visible(_))
    }

    #[must_use]
    pub const fn snapshot(&self) -> Option<&BarChipSnapshot> {
        match self {
            Self::Hidden => None,
            Self::Visible(snap) => Some(snap),
        }
    }
}

/// Deterministic state machine computing [`BarChipState`] from live supervised sessions
/// and desktop lock state.
#[derive(Clone, Debug, Default)]
pub struct BarChipStateMachine {
    sessions: BTreeMap<String, SupervisedSessionEntry>,
    session_locked: bool,
}

impl BarChipStateMachine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or update a supervised CLI session.
    pub fn upsert_session(&mut self, entry: SupervisedSessionEntry) {
        self.sessions.insert(entry.session_id.clone(), entry);
    }

    /// Transition an existing session into a new [`SessionActivityState`].
    pub fn set_session_state(&mut self, session_id: &str, state: SessionActivityState) -> bool {
        if let Some(entry) = self.sessions.get_mut(session_id) {
            entry.state = state;
            true
        } else {
            false
        }
    }

    /// Remove a disconnected/closed session.
    pub fn remove_session(&mut self, session_id: &str) -> Option<SupervisedSessionEntry> {
        self.sessions.remove(session_id)
    }

    /// Clear all sessions (returns the bar chip to [`BarChipState::Hidden`]).
    pub fn clear_sessions(&mut self) {
        self.sessions.clear();
    }

    /// Update desktop lock state (`true` suppresses all sensitive details immediately).
    pub fn set_locked(&mut self, locked: bool) {
        self.session_locked = locked;
    }

    #[must_use]
    pub const fn is_locked(&self) -> bool {
        self.session_locked
    }

    /// Compute the current [`BarChipState`].
    #[must_use]
    pub fn state(&self) -> BarChipState {
        if self.sessions.is_empty() {
            return BarChipState::Hidden;
        }

        let mut counts = BarChipCounts::default();
        for entry in self.sessions.values() {
            match entry.state {
                SessionActivityState::Working { .. } => counts.working += 1,
                SessionActivityState::Waiting { .. } => counts.waiting += 1,
                SessionActivityState::Problem { .. } => counts.problem += 1,
                SessionActivityState::HumanTakeover { .. } => counts.human_takeover += 1,
            }
        }

        let mut segments = Vec::new();
        let mut aria_parts = Vec::new();
        if counts.working > 0 {
            segments.push(BarChipSegment {
                role: SupervisionRole::Working,
                glyph: "▸".to_owned(),
                count: counts.working,
                label: "working".to_owned(),
            });
            aria_parts.push(format!("{} working", counts.working));
        }
        if counts.waiting > 0 {
            segments.push(BarChipSegment {
                role: SupervisionRole::Waiting,
                glyph: "⏸".to_owned(),
                count: counts.waiting,
                label: "waiting".to_owned(),
            });
            aria_parts.push(format!("{} waiting", counts.waiting));
        }
        if counts.problem > 0 {
            segments.push(BarChipSegment {
                role: SupervisionRole::Problem,
                glyph: "●".to_owned(),
                count: counts.problem,
                label: "problem".to_owned(),
            });
            aria_parts.push(format!("{} problem", counts.problem));
        }
        if counts.human_takeover > 0 {
            segments.push(BarChipSegment {
                role: SupervisionRole::HumanControl,
                glyph: "◈".to_owned(),
                count: counts.human_takeover,
                label: "You".to_owned(),
            });
            aria_parts.push(format!("{} You", counts.human_takeover));
        }

        let accessible_label = if self.session_locked {
            format!("CLI connections (locked), {}", aria_parts.join(", "))
        } else {
            format!("CLI connections, {}", aria_parts.join(", "))
        };

        // Order flyout items by urgency: Waiting -> Problem -> HumanTakeover -> Working.
        let mut ordered: Vec<&SupervisedSessionEntry> = self.sessions.values().collect();
        ordered.sort_by_key(|e| {
            (
                match e.state {
                    SessionActivityState::Waiting { .. } => 0u8,
                    SessionActivityState::Problem { .. } => 1,
                    SessionActivityState::HumanTakeover { .. } => 2,
                    SessionActivityState::Working { .. } => 3,
                },
                e.session_id.as_str(),
            )
        });

        // When locked, omit/suppress all identifying flyout details so origins,
        // workspaces, client names, and summaries never reach lock-screen surfaces.
        let flyout_items = if self.session_locked {
            Vec::new()
        } else {
            ordered
                .into_iter()
                .map(|entry| BarFlyoutItem {
                    session_id: entry.session_id.clone(),
                    role: entry.state.role(),
                    glyph: entry.state.glyph().to_owned(),
                    state_label: entry.state.state_label().to_owned(),
                    client_label: entry.client_label.clone(),
                    machine: entry.machine.clone(),
                    workspace_name: entry.workspace_name.clone(),
                    origin: entry.origin.clone(),
                    summary: entry.state.summary().to_owned(),
                    decision_id: entry.state.decision_id().map(str::to_owned),
                    tab_id: entry.tab_id,
                    window_id: entry.window_id,
                    masked: false,
                })
                .collect()
        };

        BarChipState::Visible(BarChipSnapshot {
            version: BAR_CONTRACT_VERSION,
            locked: self.session_locked,
            counts,
            segments,
            accessible_label,
            flyout_items,
        })
    }
}

/// Urgency tier for Omarchy desktop notifications.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationUrgency {
    Low,
    #[default]
    Normal,
    Critical,
}

/// Category of browser desktop notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    ApprovalRequest,
    PrivateHandoff,
    SessionProblem,
    ExternalLinkOpenedBackground,
    CrossProfileRouted,
}

/// Stored desktop notification record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopNotification {
    pub id: String,
    pub kind: NotificationKind,
    pub urgency: NotificationUrgency,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<TabId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<WindowId>,
    pub dismissed: bool,
    /// True whenever an unresolved decision still waits in the bar chip even if dismissed.
    pub pending_in_chip: bool,
}

impl DesktopNotification {
    /// Produce a lock-aware view for desktop notification display.
    ///
    /// When `locked == true`, masks title, body, origin, and decision details so
    /// sensitive sites or 2FA steps never appear on the lock screen.
    #[must_use]
    pub fn render(&self, locked: bool) -> NotificationView {
        if locked {
            let generic_title = match self.kind {
                NotificationKind::ApprovalRequest | NotificationKind::PrivateHandoff => {
                    "Omasium — Pending request"
                }
                NotificationKind::SessionProblem => "Omasium — Session attention needed",
                NotificationKind::ExternalLinkOpenedBackground
                | NotificationKind::CrossProfileRouted => "Omasium — Notification",
            };
            NotificationView {
                id: self.id.clone(),
                kind: self.kind,
                urgency: self.urgency,
                title: generic_title.to_owned(),
                body: "Unlock session to inspect details".to_owned(),
                origin: None,
                masked: true,
                pending_in_chip: self.pending_in_chip,
            }
        } else {
            NotificationView {
                id: self.id.clone(),
                kind: self.kind,
                urgency: self.urgency,
                title: self.title.clone(),
                body: self.body.clone(),
                origin: self.origin.clone(),
                masked: false,
                pending_in_chip: self.pending_in_chip,
            }
        }
    }
}

/// Rendered notification payload suitable for Omarchy desktop notification surfaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationView {
    pub id: String,
    pub kind: NotificationKind,
    pub urgency: NotificationUrgency,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    pub masked: bool,
    pub pending_in_chip: bool,
}

/// Manages active desktop notifications while enforcing the invariant that dismissing
/// a notification toast leaves any pending approval/hand-off intact in the bar chip.
#[derive(Clone, Debug, Default)]
pub struct NotificationCenter {
    items: BTreeMap<String, DesktopNotification>,
}

impl NotificationCenter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Post or update a desktop notification.
    pub fn post(&mut self, mut notification: DesktopNotification) {
        if notification.decision_id.is_some() {
            notification.pending_in_chip = true;
        }
        self.items.insert(notification.id.clone(), notification);
    }

    /// Dismiss a desktop notification toast (`Super+Alt+,`).
    ///
    /// Leaves `pending_in_chip = true` if the notification carries an unresolved `decision_id`.
    pub fn dismiss(&mut self, id: &str) -> bool {
        if let Some(item) = self.items.get_mut(id) {
            item.dismissed = true;
            if item.decision_id.is_some() {
                item.pending_in_chip = true;
            }
            true
        } else {
            false
        }
    }

    /// Mark an explicit human decision as resolved, clearing its pending status.
    pub fn resolve_decision(&mut self, decision_id: &str) -> usize {
        let mut resolved = 0;
        for item in self.items.values_mut() {
            if item.decision_id.as_deref() == Some(decision_id) {
                item.pending_in_chip = false;
                item.dismissed = true;
                resolved += 1;
            }
        }
        resolved
    }

    /// Return currently undismissed notifications, masked if `locked == true`.
    #[must_use]
    pub fn visible(&self, locked: bool) -> Vec<NotificationView> {
        self.items
            .values()
            .filter(|n| !n.dismissed)
            .map(|n| n.render(locked))
            .collect()
    }

    /// Return all notifications still representing unresolved pending chip requests
    /// (including those whose desktop toast was dismissed).
    #[must_use]
    pub fn pending_requests(&self) -> Vec<&DesktopNotification> {
        self.items.values().filter(|n| n.pending_in_chip).collect()
    }
}

/// Top-level JSON envelope exchanged with a lightweight Quickshell Omarchy bar integration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BarProtocolMessage {
    ChipUpdated {
        state: BarChipState,
    },
    NotificationPosted {
        notification: NotificationView,
    },
    NotificationDismissed {
        id: String,
        still_pending_in_chip: bool,
    },
}
