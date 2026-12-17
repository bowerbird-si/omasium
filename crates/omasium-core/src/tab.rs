//! Core logical [`Tab`] entity decoupled from visible rail index and live
//! engine view handles.

use crate::id::{FolderId, PinId, ProfileId, SplitPairId, TabId, WindowId};
use crate::lifecycle::{MemoryPolicy, ProtectionReason, TabLifecycleState, TabLifecycleTier};
use omasium_engine::{DocumentId, ViewId};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Logical browser tab owned by at most one [`WindowId`] at any instant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    pub id: TabId,
    pub window_id: WindowId,
    /// Actual profile bound at creation time; preserved even if the containing
    /// workspace's profile assignment later changes.
    pub profile_id: ProfileId,
    /// Parent tab that opened this tab (`docs/organization.md` §5).
    pub opener_tab_id: Option<TabId>,
    /// Optional workspace/window pin linked to this tab.
    pub pin_id: Option<PinId>,
    /// Optional Global Pin linked to this tab.
    pub global_pin_id: Option<PinId>,
    /// Optional bounded 2-pane split pair containing this tab.
    pub split_pair_id: Option<SplitPairId>,
    /// Optional tab-group folder (`FolderKind::Dynamic`) containing this unpinned tab.
    #[serde(default)]
    pub folder_id: Option<FolderId>,
    /// Active engine view handle (`None` when `T4: Hibernated` or `T5: Cold`).
    pub view_id: Option<ViewId>,
    /// Latest accepted committed main-frame document generation.
    pub current_document_id: Option<DocumentId>,
    pub current_url: String,
    pub title: String,
    pub is_loading: bool,
    pub has_post_data: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub crashed: bool,
    pub is_private: bool,
    pub lifecycle: TabLifecycleState,
}

impl Tab {
    /// Whether this tab is currently pinned (workspace/window pin or Global Pin).
    #[must_use]
    pub const fn is_pinned(&self) -> bool {
        self.pin_id.is_some() || self.global_pin_id.is_some()
    }

    /// Whether this tab's URL and method are safely replayable for hibernation.
    #[must_use]
    pub fn is_replayable_for_hibernation(&self) -> bool {
        if self.is_private || self.has_post_data || self.lifecycle.before_unload_protected {
            return false;
        }
        let url = self.current_url.trim();
        !(url.is_empty() || url.starts_with("blob:") || url.starts_with("data:"))
    }

    /// Evaluate all active [`ProtectionReason`] flags on this tab at `now`.
    #[must_use]
    pub fn protection_reasons(
        &self,
        now: Duration,
        policy: &MemoryPolicy,
    ) -> Vec<ProtectionReason> {
        let mut reasons = Vec::new();
        if self.lifecycle.observed.is_visible() || self.lifecycle.desired.is_visible() {
            reasons.push(ProtectionReason::Visible);
        }
        if self.lifecycle.active_draft {
            reasons.push(ProtectionReason::ActiveDraft);
        }
        if self.lifecycle.audible
            || self
                .lifecycle
                .in_media_grace_period(now, policy.media_grace_period)
        {
            reasons.push(ProtectionReason::Audible);
        }
        if self.lifecycle.webrtc {
            reasons.push(ProtectionReason::WebRtc);
        }
        if !self.lifecycle.active_downloads.is_empty() {
            reasons.push(ProtectionReason::ActiveDownload);
        }
        if self.lifecycle.pip {
            reasons.push(ProtectionReason::Pip);
        }
        if !self.lifecycle.active_loans.is_empty() {
            reasons.push(ProtectionReason::ActiveLoan);
        }
        if !self.lifecycle.active_grants.is_empty() {
            reasons.push(ProtectionReason::ActiveGrant);
        }
        if self.lifecycle.keep_awake {
            reasons.push(ProtectionReason::KeepAwake);
        }
        if self.is_loading {
            reasons.push(ProtectionReason::PendingNavigation);
        }
        if self.lifecycle.detach_in_progress {
            reasons.push(ProtectionReason::DetachInProgress);
        }
        if self.is_pinned() && policy.protect_pinned_from_hibernate {
            reasons.push(ProtectionReason::PinnedProtected);
        }
        if !self.is_replayable_for_hibernation() {
            reasons.push(ProtectionReason::NonReplayable);
        }
        reasons
    }

    /// Collect only reasons that block transitioning to `T3: Frozen`.
    #[must_use]
    pub fn freeze_blockers(&self, now: Duration, policy: &MemoryPolicy) -> Vec<ProtectionReason> {
        self.protection_reasons(now, policy)
            .into_iter()
            .filter(|r| r.blocks_freeze())
            .collect()
    }

    /// Collect all reasons that block transitioning to `T4: Hibernated`.
    #[must_use]
    pub fn hibernate_blockers(
        &self,
        now: Duration,
        policy: &MemoryPolicy,
    ) -> Vec<ProtectionReason> {
        self.protection_reasons(now, policy)
            .into_iter()
            .filter(|r| r.blocks_hibernate())
            .collect()
    }

    /// Current observed lifecycle tier.
    #[must_use]
    pub const fn tier(&self) -> TabLifecycleTier {
        self.lifecycle.observed
    }
}
