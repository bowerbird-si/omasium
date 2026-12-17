//! Tiered RAM lifecycle state machine (`T0`–`T5`) and strict protection rules
//! (`docs/memory.md` §2).

use crate::id::{ProfileId, TabId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::time::Duration;

/// Tiered RAM lifecycle state of a tab (`docs/memory.md` §2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TabLifecycleTier {
    /// `T0`: Live, presented, and actively focused for keyboard input.
    T0Focused,
    /// `T1`: Live and presented on screen, but unfocused (e.g. sibling split
    /// pane or visible tab in an unfocused window).
    T1VisibleUnfocused,
    /// `T2`: Live, hidden (`WasHidden(true)`), no presentation slots held.
    T2Hidden,
    /// `T3`: Live, hidden, frozen via `Page.setWebLifecycleState("frozen")`.
    T3Frozen,
    /// `T4`: Closed cooperatively via `CloseBrowser(false)` after `OnBeforeClose`;
    /// bounded restore metadata retained, zero live engine view.
    T4Hibernated,
    /// `T5`: Cold metadata-only tab (never instantiated this session); zero live engine view.
    T5Cold,
}

impl TabLifecycleTier {
    /// Whether this tier holds a live engine view.
    #[must_use]
    pub const fn is_live(self) -> bool {
        matches!(
            self,
            Self::T0Focused | Self::T1VisibleUnfocused | Self::T2Hidden | Self::T3Frozen
        )
    }

    /// Whether this tier is currently presented on screen (`T0` or `T1`).
    #[must_use]
    pub const fn is_visible(self) -> bool {
        matches!(self, Self::T0Focused | Self::T1VisibleUnfocused)
    }

    /// Whether this tier holds zero live Chromium views (`T4` or `T5`).
    #[must_use]
    pub const fn is_unloaded(self) -> bool {
        matches!(self, Self::T4Hibernated | Self::T5Cold)
    }
}

/// Protection reasons enforced by the lifecycle policy (`docs/memory.md` §2.2).
///
/// No pressure signal, soft tab cap, or bulk command may bypass active protections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ProtectionReason {
    /// Tab is visible on screen (`T0` or `T1`). Blocks both freeze and hibernate.
    Visible,
    /// Unsaved or uncertain form draft / IME composition / cancelled beforeunload.
    /// Blocks both freeze and hibernate.
    ActiveDraft,
    /// Playing or recently active audio/media (including grace period).
    /// Blocks both freeze and hibernate.
    Audible,
    /// Active WebRTC call, screen share, or real-time media capture.
    /// Blocks both freeze and hibernate.
    WebRtc,
    /// Active or paused download associated with the tab.
    /// Blocks both freeze and hibernate.
    ActiveDownload,
    /// Picture-in-Picture window active for this tab.
    /// Blocks both freeze and hibernate.
    Pip,
    /// Active live text/region loan shared with an external client.
    /// Blocks both freeze and hibernate.
    ActiveLoan,
    /// Active external automation grant, wait, takeover, or private hand-off.
    /// Blocks both freeze and hibernate.
    ActiveGrant,
    /// Pinned tab or `freeze_only` rule: eligible for `T3` freeze if otherwise
    /// safe, but strictly blocked from automatic `T4` hibernation.
    PinnedProtected,
    /// Explicit user or site `keep_awake` override. Blocks both freeze and hibernate.
    KeepAwake,
    /// Navigation currently in flight. Blocks both freeze and hibernate.
    PendingNavigation,
    /// Cross-window detach/re-attach in progress. Blocks both freeze and hibernate.
    DetachInProgress,
    /// Private session, POST document, `blob:`/`data:` URL, or otherwise
    /// non-replayable page: blocks automatic `T4` hibernation.
    NonReplayable,
}

impl ProtectionReason {
    /// Whether this protection blocks transitioning to `T3: Frozen`.
    #[must_use]
    pub const fn blocks_freeze(self) -> bool {
        !matches!(self, Self::PinnedProtected | Self::NonReplayable)
    }

    /// Whether this protection blocks transitioning to `T4: Hibernated`.
    #[must_use]
    pub const fn blocks_hibernate(self) -> bool {
        true
    }
}

/// Bounded restore metadata captured prior to cooperative `T4` hibernation.
///
/// Excludes private tabs, credentials, form values, loans, and active grants.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HibernateRecord {
    pub url: String,
    pub title: String,
    pub profile_id: ProfileId,
    pub zoom: f32,
    pub scroll_y: f32,
    pub hibernated_at: Duration,
}

/// Asynchronous lifecycle operation currently in flight on the engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PendingLifecycleOp {
    Freezing {
        revision: u64,
    },
    Thawing {
        revision: u64,
    },
    ClosingForHibernation {
        revision: u64,
        pending_record: HibernateRecord,
    },
}

/// Configurable RAM lifecycle policy (`docs/memory.md` §2.1 & §6).
///
/// Automatic hibernation is **off by default** (`auto_hibernate_enabled = false`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryPolicy {
    /// Continuous hidden duration before transitioning `T2 -> T3` (default 5 min).
    pub freeze_after: Option<Duration>,
    /// Automatic hibernation (`T2`/`T3 -> T4`). Strictly `false` by default.
    pub auto_hibernate_enabled: bool,
    /// Continuous hidden duration before automatic hibernation candidate
    /// selection when `auto_hibernate_enabled` is `true` (default 30 min).
    pub hibernate_after: Option<Duration>,
    /// Soft live human browser target (default 16); triggers LRU hibernation
    /// candidate checks only when `auto_hibernate_enabled` is `true` and never
    /// overrides protections.
    pub max_live_tabs: usize,
    /// Whether pinned tabs carry [`ProtectionReason::PinnedProtected`] (`freeze_only`).
    pub protect_pinned_from_hibernate: bool,
    /// Post-media grace period during which a recently audible tab stays protected.
    pub media_grace_period: Duration,
}

impl Default for MemoryPolicy {
    fn default() -> Self {
        Self {
            freeze_after: Some(Duration::from_secs(300)),
            auto_hibernate_enabled: false,
            hibernate_after: Some(Duration::from_secs(1800)),
            max_live_tabs: 16,
            protect_pinned_from_hibernate: true,
            media_grace_period: Duration::from_secs(30),
        }
    }
}

/// Per-tab lifecycle tracking keeping observed state, desired state, and
/// pending operation strictly separated (`docs/memory.md` §2.1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabLifecycleState {
    pub observed: TabLifecycleTier,
    pub desired: TabLifecycleTier,
    pub pending: Option<PendingLifecycleOp>,
    /// Monotonic instant when the tab continuously entered `T2: Hidden`
    /// (`None` while visible or unloaded).
    pub hidden_since: Option<Duration>,
    /// Last monotonic instant the tab was focused (`T0`), used for LRU victim ranking.
    pub last_focused_at: Duration,
    /// Last monotonic instant media/WebRTC/PiP was observed active (for grace period).
    pub last_media_active_at: Option<Duration>,
    /// Monotonic activity revision echoed to the engine on freeze/close commands.
    pub activity_revision: u64,
    pub active_draft: bool,
    pub audible: bool,
    pub webrtc: bool,
    pub pip: bool,
    pub active_downloads: BTreeSet<u64>,
    pub active_loans: BTreeSet<String>,
    pub active_grants: BTreeSet<String>,
    pub keep_awake: bool,
    pub detach_in_progress: bool,
    pub before_unload_protected: bool,
    pub zoom: f32,
    pub scroll_y: f32,
    pub hibernate_record: Option<HibernateRecord>,
}

impl TabLifecycleState {
    /// Initialize lifecycle state for a newly created tab.
    #[must_use]
    pub fn new(initial_tier: TabLifecycleTier, now: Duration) -> Self {
        Self {
            observed: initial_tier,
            desired: initial_tier,
            pending: None,
            hidden_since: if initial_tier == TabLifecycleTier::T2Hidden {
                Some(now)
            } else {
                None
            },
            last_focused_at: now,
            last_media_active_at: None,
            activity_revision: 1,
            active_draft: false,
            audible: false,
            webrtc: false,
            pip: false,
            active_downloads: BTreeSet::new(),
            active_loans: BTreeSet::new(),
            active_grants: BTreeSet::new(),
            keep_awake: false,
            detach_in_progress: false,
            before_unload_protected: false,
            zoom: 1.0,
            scroll_y: 0.0,
            hibernate_record: None,
        }
    }

    /// Whether media/audio was recently active within `grace_period`.
    #[must_use]
    pub fn in_media_grace_period(&self, now: Duration, grace_period: Duration) -> bool {
        self.last_media_active_at
            .is_some_and(|t| now.saturating_sub(t) < grace_period)
    }
}

/// Summary emitted by a single [`crate::BrowserState::tick_lifecycle`] pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LifecycleTickReport {
    /// Tabs for which `Page.setWebLifecycleState("frozen")` was dispatched.
    pub freeze_requested: Vec<TabId>,
    /// Tabs thawed from `T3` while hidden prior to cooperative hibernation.
    pub thawed_for_hibernation: Vec<TabId>,
    /// Tabs for which cooperative `CloseBrowser(false)` hibernation was dispatched.
    pub hibernation_requested: Vec<TabId>,
    /// Hidden tabs evaluated and skipped due to active protection reasons.
    pub skipped_protected: Vec<(TabId, Vec<ProtectionReason>)>,
}
