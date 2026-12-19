//! Ordered, bounded RAM pressure response engine, protection guards,
//! explainability API, and empirical footprint budget checker
//! (`docs/memory.md` §2, §4, §6, §7; `docs/phase-3-ram-probes.md` E1–E5).
//!
//! # Hard Phase 3 `E2` Invariant
//! Synthetic Chromium CDP `Memory.simulatePressureNotification` (and
//! `Memory.forciblyPurgeJavaScriptMemory`) are **strictly forbidden**.
//! Every pressure response is driven through Omasium's native 5-stage ladder:
//! 1. Retire hidden GPU surface pools (`E4`: `-337.67 MiB` DRM on Retina 2×).
//! 2. Emit bounded thumbnail / decoded cache trim directives.
//! 3. Freeze eligible background tabs (`T2 -> T3`, LRU order, bounded per tick).
//! 4. Cooperatively hibernate oldest eligible background tabs (`T3 -> T4` via
//!    `CloseBrowser(false)`, bounded per tick, skipping ALL protected tabs).
//! 5. Under `Critical` pressure, emit worker-slice trim and idle profile service
//!    release directives.

use crate::confinement::ProfileCacheBudget;
use crate::pressure::{
    MemoryPreset, PressureEvaluation, PressureLevel, PressureStateMachine, RamPolicy,
    SYNTHETIC_CDP_PRESSURE_ALLOWED,
};
use crate::telemetry::{EffectiveHeadroom, SystemMemorySample, SystemMemorySource};
use omasium_config::{ProtectPinnedMode, SiteMemoryPolicy};
use omasium_core::{
    BrowserState, CoreError, EventProcessReport, ProfileId, ProtectionReason, Tab, TabId,
    TabLifecycleTier,
};
use omasium_engine::{Engine, EngineError, TabLifecycleOp, ViewId, WebLifecycleState};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::time::Duration;
use thiserror::Error;
use url::Url;

/// CDP methods strictly forbidden by Phase 3 `E2` NO-GO and `docs/memory.md` §3.1 & §8.3.
pub const FORBIDDEN_CDP_METHODS: &[&str] = &[
    "Memory.simulatePressureNotification",
    "Memory.forciblyPurgeJavaScriptMemory",
];

/// Errors emitted by [`RamEngine`] operations and invariant guards.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum RamError {
    #[error("core state error: {0}")]
    Core(#[from] CoreError),
    #[error("engine error: {0}")]
    Engine(#[from] EngineError),
    #[error("unknown tab {0}")]
    UnknownTab(TabId),
    #[error("forbidden CDP method '{method}': {reason}")]
    ForbiddenCdpMethod {
        method: String,
        reason: &'static str,
    },
}

/// Validate that a proposed CDP method is not on the Phase 3 `E2` / §8.3 NO-GO list.
pub fn validate_cdp_method(method: &str) -> Result<(), RamError> {
    let trimmed = method.trim();
    if trimmed.eq_ignore_ascii_case("Memory.simulatePressureNotification") {
        return Err(RamError::ForbiddenCdpMethod {
            method: trimmed.to_owned(),
            reason: "Phase 3 E2 NO-GO: reclaimed 0.00 MiB Pss_Anon while faulting +18 MiB Pss_File",
        });
    }
    if trimmed.eq_ignore_ascii_case("Memory.forciblyPurgeJavaScriptMemory") {
        return Err(RamError::ForbiddenCdpMethod {
            method: trimmed.to_owned(),
            reason: "docs/memory.md §3.1/§8.3 NO-GO: destroys live V8 contexts and SPA state",
        });
    }
    Ok(())
}

/// Detect whether `raw_url` targets a local loopback / development origin
/// (`localhost`, `*.localhost`, `*.local`, `127.0.0.0/8`, `[::1]`, `0.0.0.0`).
#[must_use]
pub fn is_localhost_dev_origin(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") {
        return true;
    }
    if let Ok(ip) = lower.parse::<IpAddr>() {
        return ip.is_loopback() || ip.is_unspecified();
    }
    false
}

/// Match a tab URL's host against a configured site pattern (exact host or subdomain suffix).
fn site_pattern_matches_url(pattern: &str, raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    let pat = pattern.trim().trim_start_matches("*.").to_ascii_lowercase();
    if pat.is_empty() {
        return false;
    }
    host_lower == pat || host_lower.ends_with(&format!(".{pat}"))
}

// ---------------------------------------------------------------------------
// Protection Reasons (composing directly with omasium_core::ProtectionReason)
// ---------------------------------------------------------------------------

/// Complete protection classification for a tab, composing directly with
/// [`omasium_core::ProtectionReason`] without duplicating core enum variants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TabProtection {
    /// Core lifecycle protection reason owned by `omasium-core`.
    Core(ProtectionReason),
    /// Tab is currently displayed as a visible 2-pane split pane (`T0` or `T1`).
    VisibleSplitPane,
    /// Tab serves a localhost / loopback development server.
    LocalhostDevOrigin,
    /// Tab was recently focused/interacted with inside `interaction_grace_period`.
    RecentUserInteraction { remaining_secs: u64 },
    /// Pinned tab protected with `ProtectPinnedMode::KeepAwake` (blocks freeze & hibernate).
    PinnedKeepAwake,
    /// Site-specific rule from `OmasiumConfig::sites`.
    SiteRule {
        pattern: String,
        policy: SiteMemoryPolicy,
    },
}

impl TabProtection {
    /// Whether this protection blocks transitioning to `T3: Frozen`.
    #[must_use]
    pub const fn blocks_freeze(&self) -> bool {
        match self {
            Self::Core(r) => r.blocks_freeze(),
            Self::VisibleSplitPane
            | Self::LocalhostDevOrigin
            | Self::RecentUserInteraction { .. }
            | Self::PinnedKeepAwake => true,
            Self::SiteRule { policy, .. } => matches!(policy, SiteMemoryPolicy::KeepAwake),
        }
    }

    /// Whether this protection blocks cooperative `T4: Hibernated` eviction.
    #[must_use]
    pub const fn blocks_hibernate(&self) -> bool {
        match self {
            Self::Core(r) => r.blocks_hibernate(),
            Self::VisibleSplitPane
            | Self::LocalhostDevOrigin
            | Self::RecentUserInteraction { .. }
            | Self::PinnedKeepAwake => true,
            Self::SiteRule { policy, .. } => {
                matches!(
                    policy,
                    SiteMemoryPolicy::KeepAwake | SiteMemoryPolicy::FreezeOnly
                )
            }
        }
    }

    /// Concise human-readable label for the `About` tab and `omasium memory status` CLI.
    #[must_use]
    pub fn human_label(&self) -> String {
        match self {
            Self::Core(ProtectionReason::Visible) => "visible on screen".to_owned(),
            Self::Core(ProtectionReason::ActiveDraft) => "unsaved draft / dirty form".to_owned(),
            Self::Core(ProtectionReason::Audible) => "playing audio (or media grace)".to_owned(),
            Self::Core(ProtectionReason::WebRtc) => "active WebRTC / camera / mic".to_owned(),
            Self::Core(ProtectionReason::ActiveDownload) => "active download".to_owned(),
            Self::Core(ProtectionReason::Pip) => "Picture-in-Picture active".to_owned(),
            Self::Core(ProtectionReason::ActiveLoan) => "active live content loan".to_owned(),
            Self::Core(ProtectionReason::ActiveGrant) => "active agent automation grant".to_owned(),
            Self::Core(ProtectionReason::PinnedProtected) => "pinned tab (freeze_only)".to_owned(),
            Self::Core(ProtectionReason::KeepAwake) => "explicit keep_awake rule".to_owned(),
            Self::Core(ProtectionReason::PendingNavigation) => "navigation in progress".to_owned(),
            Self::Core(ProtectionReason::DetachInProgress) => {
                "window detach in progress".to_owned()
            }
            Self::Core(ProtectionReason::NonReplayable) => {
                "private / POST / non-replayable document".to_owned()
            }
            Self::VisibleSplitPane => "visible split pane".to_owned(),
            Self::LocalhostDevOrigin => "localhost / dev origin".to_owned(),
            Self::RecentUserInteraction { remaining_secs } => {
                format!("recent user interaction ({remaining_secs}s grace remaining)")
            }
            Self::PinnedKeepAwake => "pinned tab (keep_awake)".to_owned(),
            Self::SiteRule { pattern, policy } => match policy {
                SiteMemoryPolicy::KeepAwake => format!("site rule '{pattern}' (keep_awake)"),
                SiteMemoryPolicy::FreezeOnly => format!("site rule '{pattern}' (freeze_only)"),
                SiteMemoryPolicy::Default => format!("site rule '{pattern}' (default)"),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Ordered Ladder Stages & Typed Directives
// ---------------------------------------------------------------------------

/// Strict ordered stages executed during a single [`RamEngine::tick`] pass
/// (`docs/memory.md` §4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LadderStage {
    /// Stage 1: Retire owned GPU surface pools for all hidden tabs (`E4`).
    Stage1RetireHiddenSurfaces,
    /// Stage 2: Emit bounded cache / thumbnail trim and prewarm pause directives.
    Stage2TrimCaches,
    /// Stage 3: Freeze eligible `T2 -> T3` background tabs in LRU order.
    Stage3FreezeBackground,
    /// Stage 4: Cooperatively hibernate oldest eligible `T3 -> T4` tabs (`CloseBrowser(false)`).
    Stage4HibernateBackground,
    /// Stage 5: Under `Critical` pressure, trim idle agent workers and release idle profile services.
    Stage5CriticalWorkerAndProfileTrim,
}

/// Aggressiveness level for decoded shell/image cache trims.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheTrimLevel {
    Moderate,
    Aggressive,
    Critical,
}

/// Non-CEF shell/host directives emitted by [`RamEngine::tick`].
///
/// Intentionally contains **zero** variant for synthetic CDP
/// `Memory.simulatePressureNotification` (Phase 3 `E2` NO-GO).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RamDirective {
    /// `E4` invariant: immediately retire the owned 3-slot Vulkan/DMA-BUF surface
    /// pool for a hidden tab (`WasHidden(true)` alone frees `0 MiB`).
    RetireHiddenSurfacePool { tab_id: TabId, view_id: ViewId },
    /// Pause speculative link prewarms and spare preloading (`P1+`).
    PauseSpeculativePrewarms,
    /// Defer launching new external agent workers until pressure subsides (`P2+`).
    DeferNewAgentWorkers,
    /// Trim the profile-partitioned encoded thumbnail LRU down to `target_max_bytes`.
    TrimThumbnails { target_max_bytes: u64 },
    /// Trim decoded shell previews, favicons, and disposable decoded caches.
    TrimDecodedCaches { level: CacheTrimLevel },
    /// Under `Critical` pressure, freeze/suspend idle external agent workers in
    /// `app-omasium-agents.slice`.
    TrimIdleAgentWorkers {
        idle_freeze_after: Option<Duration>,
        idle_suspend_after: Option<Duration>,
    },
    /// Under `Critical` pressure, release idle non-active profile background services
    /// (never closes active tabs or drops persistent credentials).
    ReleaseIdleProfileServices { profile_ids: Vec<ProfileId> },
}

impl RamDirective {
    /// Always `false`: synthetic `Memory.simulatePressureNotification` is forbidden by Phase 3 `E2`.
    #[must_use]
    pub const fn is_synthetic_cdp_pressure(&self) -> bool {
        let _ = self;
        SYNTHETIC_CDP_PRESSURE_ALLOWED
    }
}

/// Outcome returned by a single [`RamEngine::tick`] evaluation pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RamTickReport {
    pub evaluated_at: Duration,
    pub pressure: PressureEvaluation,
    pub headroom: EffectiveHeadroom,
    /// Exact ordered stages that ran during this tick.
    pub stages_executed: Vec<LadderStage>,
    /// Typed host/shell directives emitted in strict ladder order.
    pub directives: Vec<RamDirective>,
    /// Tabs for which `Page.setWebLifecycleState("frozen")` was dispatched (`T2 -> T3`).
    pub freeze_requested: Vec<TabId>,
    /// Tabs for which cooperative `CloseBrowser(false)` hibernation was dispatched (`T3/T2 -> T4`).
    pub hibernation_requested: Vec<TabId>,
    /// Hidden tabs evaluated and skipped due to active protections.
    pub skipped_protected: Vec<(TabId, Vec<TabProtection>)>,
    /// `true` when `Critical` pressure persisted with zero remaining eligible victims
    /// because all remaining live tabs are protected (`docs/memory.md` §4.2).
    pub unresolved_pressure: bool,
    pub unresolved_protected_count: usize,
    /// Whether pressure-driven eviction was throttled by `action_cooldown`.
    pub cooldown_active: bool,
}

// ---------------------------------------------------------------------------
// Explainability API (`About` tab & `omasium memory status` CLI)
// ---------------------------------------------------------------------------

/// Next scheduled automatic lifecycle transition for a tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduledTransition {
    FreezeToT3,
    HibernateToT4,
}

/// Predicted next automatic transition and remaining ETA.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextTransitionEta {
    pub target_tier: TabLifecycleTier,
    pub transition: ScheduledTransition,
    pub eta: Duration,
}

/// Audit entry recording the most recent lifecycle transition performed on a tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastTransitionRecord {
    pub from_tier: TabLifecycleTier,
    pub to_tier: TabLifecycleTier,
    pub at_monotonic: Duration,
    pub reason: String,
}

/// Complete explainability snapshot for one tab, ready for the `About` tab and
/// `omasium memory status --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabMemoryExplanation {
    pub tab_id: TabId,
    pub url: String,
    pub title: String,
    pub tier: TabLifecycleTier,
    pub desired_tier: TabLifecycleTier,
    pub has_live_view: bool,
    pub gpu_surface_pool_retired: bool,
    pub protections: Vec<TabProtection>,
    pub freeze_blockers: Vec<TabProtection>,
    pub hibernate_blockers: Vec<TabProtection>,
    /// Continuous duration spent hidden (`None` while visible or unloaded).
    pub idle_duration: Option<Duration>,
    /// Elapsed monotonic time since the tab was last focused (`T0`).
    pub since_last_focus: Duration,
    /// Next scheduled automatic transition ETA (`None` when blocked, visible, or unloaded).
    pub next_transition: Option<NextTransitionEta>,
    /// Last transition executed by [`RamEngine`] for this tab, if any.
    pub last_transition: Option<LastTransitionRecord>,
    /// Concise human-readable reason explaining why this tab was kept alive or transitioned.
    pub summary: String,
}

/// Result returned when activating/waking a tab through [`RamEngine::wake_and_activate_tab`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WakeRestoreOutcome {
    pub tab_id: TabId,
    pub from_tier: TabLifecycleTier,
    pub to_tier: TabLifecycleTier,
    pub view_id: Option<ViewId>,
    pub restored_url: String,
    pub restore_zoom: f32,
    pub restore_scroll_y: f32,
    pub had_hibernate_record: bool,
    /// `false` for `T3 -> T0` instant thaw (zero reload, draft/JS intact);
    /// `true` for `T4/T5 -> T0` fresh view navigation.
    pub required_reload: bool,
}

/// Aggregate tab counts across all `T0`–`T5` tiers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierCounts {
    pub t0_focused: usize,
    pub t1_visible_unfocused: usize,
    pub t2_hidden: usize,
    pub t3_frozen: usize,
    pub t4_hibernated: usize,
    pub t5_cold: usize,
    pub total_tabs: usize,
    pub live_views: usize,
    pub protected_live_tabs: usize,
}

/// Owner-only browser memory overview (`omasium memory --json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserMemoryStatus {
    pub pressure_level: PressureLevel,
    pub policy_preset: MemoryPreset,
    pub budget_mb: u64,
    pub max_active_renderers: usize,
    pub tier_counts: TierCounts,
    pub headroom: Option<EffectiveHeadroom>,
    pub unresolved_pressure: bool,
    /// Always `true` (Phase 3 `E2` NO-GO invariant).
    pub synthetic_cdp_pressure_disabled: bool,
    pub tabs: Vec<TabMemoryExplanation>,
}

// ---------------------------------------------------------------------------
// Empirical Footprint Estimator & docs/memory.md §7 Regression Targets
// ---------------------------------------------------------------------------

/// Target CPU/page-size architecture for §7.1 regression ceilings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchitectureTarget {
    /// Apple Silicon Asahi Linux ARM64 (`16 KiB` pages, `aurora` DRM).
    AsahiArm64_16KiB,
    /// Standard Linux x86_64 (`4 KiB` pages).
    X86_64_4KiB,
}

/// Presentation scale factor for owned 3-slot Vulkan pool estimates (`E4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayScale {
    /// `1280x800 @ 1x` (`12.38 MiB` per visible 3-slot pool, measured `E4`).
    Standard1x,
    /// `1728x1080 @ 2x` (`3456x2160` Apple tiled compressed: `~58.37 MiB` per visible 2-slot Retina pool).
    Retina2x,
}

/// Controlled scenario regression ceilings from `docs/memory.md` §7.1 (MiB summed PSS).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RegressionScenario {
    SingleJournal,
    Visited20,
    Visited50,
    Visited100,
    Visited20Plus2ActiveWorkers,
    Visited20Plus2QuiescentWorkers,
}

impl RegressionScenario {
    /// Trial summed process-tree PSS ceiling in MiB from `docs/memory.md` §7.1.
    #[must_use]
    pub const fn ceiling_mib(self, arch: ArchitectureTarget) -> u64 {
        match (self, arch) {
            (Self::SingleJournal, ArchitectureTarget::AsahiArm64_16KiB) => 440,
            (Self::SingleJournal, ArchitectureTarget::X86_64_4KiB) => 400,
            (Self::Visited20, ArchitectureTarget::AsahiArm64_16KiB) => 1150,
            (Self::Visited20, ArchitectureTarget::X86_64_4KiB) => 1000,
            (Self::Visited50, ArchitectureTarget::AsahiArm64_16KiB) => 1350,
            (Self::Visited50, ArchitectureTarget::X86_64_4KiB) => 1180,
            (Self::Visited100, ArchitectureTarget::AsahiArm64_16KiB) => 1450,
            (Self::Visited100, ArchitectureTarget::X86_64_4KiB) => 1280,
            (Self::Visited20Plus2ActiveWorkers, ArchitectureTarget::AsahiArm64_16KiB) => 1650,
            (Self::Visited20Plus2ActiveWorkers, ArchitectureTarget::X86_64_4KiB) => 1450,
            (Self::Visited20Plus2QuiescentWorkers, ArchitectureTarget::AsahiArm64_16KiB) => 1350,
            (Self::Visited20Plus2QuiescentWorkers, ArchitectureTarget::X86_64_4KiB) => 1180,
        }
    }
}

/// Modeled footprint breakdown calibrated from Phase 3 `B1`/`E4`/`E5` measurements.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FootprintEstimate {
    pub arch: ArchitectureTarget,
    pub scale: DisplayScale,
    pub tier_counts: TierCounts,
    /// Estimated summed process-tree PSS in MiB (human host + tabs + optional workers).
    pub estimated_pss_mib: f64,
    /// Estimated owned Vulkan GPU swap-slot pool memory in MiB (parallel metric; never added to PSS).
    pub estimated_owned_gpu_pool_mib: f64,
    /// Estimated saved GPU pool memory in MiB from `E4` retirement of hidden tabs.
    pub estimated_gpu_pool_saved_by_e4_mib: f64,
    pub active_workers: usize,
    pub quiescent_workers: usize,
}

impl FootprintEstimate {
    /// Estimate browser footprint from observed `T0`–`T5` tab distribution and
    /// retired GPU surface pools, calibrated to Phase 3 `B1`/`E4`/`E5` baselines.
    ///
    /// Note: `marginal_tab_pss_mib` defaults to `18.0` for local fixtures (`B1`: `+17.66 MiB/tab`)
    /// or can be raised (e.g. `40.0` MiB) to model heavy real-world web SPAs.
    #[must_use]
    pub fn from_tiers(
        tier_counts: TierCounts,
        arch: ArchitectureTarget,
        scale: DisplayScale,
        marginal_tab_pss_mib: f64,
        active_workers: usize,
        quiescent_workers: usize,
    ) -> Self {
        let base_host_pss = match arch {
            // Phase 3 B1 host_0_tabs (335.32 MiB) + compact GPUI shell overhead
            ArchitectureTarget::AsahiArm64_16KiB => 365.0,
            ArchitectureTarget::X86_64_4KiB => 330.0,
        };
        let pool_per_view_mib = match scale {
            DisplayScale::Standard1x => 12.38,
            // 2-slot cap for high-pixel Retina surfaces (>= 3.5M px, 2 * 29.19 MiB).
            DisplayScale::Retina2x => 58.37,
        };
        let active_worker_inc = match arch {
            ArchitectureTarget::AsahiArm64_16KiB => 220.0, // E5 headless ~155 MiB cgroup / <250 MiB ceiling
            ArchitectureTarget::X86_64_4KiB => 195.0,
        };
        let quiescent_worker_inc = match arch {
            ArchitectureTarget::AsahiArm64_16KiB => 90.0,
            ArchitectureTarget::X86_64_4KiB => 80.0,
        };

        let visible_tabs = tier_counts.t0_focused + tier_counts.t1_visible_unfocused;
        let hidden_live_tabs = tier_counts.t2_hidden + tier_counts.t3_frozen;
        let unloaded_tabs = tier_counts.t4_hibernated + tier_counts.t5_cold;

        // T3 frozen pages stop allocating and compress cleanly under zram (~0.80x resident PSS factor).
        let tabs_pss = (visible_tabs as f64) * marginal_tab_pss_mib
            + (tier_counts.t2_hidden as f64) * marginal_tab_pss_mib
            + (tier_counts.t3_frozen as f64) * (marginal_tab_pss_mib * 0.80)
            + (unloaded_tabs as f64) * 0.05; // ~50 KiB bounded metadata/restore record

        let workers_pss = (active_workers as f64) * active_worker_inc
            + (quiescent_workers as f64) * quiescent_worker_inc;

        Self {
            arch,
            scale,
            tier_counts,
            estimated_pss_mib: base_host_pss + tabs_pss + workers_pss,
            estimated_owned_gpu_pool_mib: (visible_tabs as f64) * pool_per_view_mib,
            estimated_gpu_pool_saved_by_e4_mib: (hidden_live_tabs as f64) * pool_per_view_mib,
            active_workers,
            quiescent_workers,
        }
    }

    /// Check whether this modeled footprint stays within the `docs/memory.md` §7.1 ceiling.
    #[must_use]
    pub fn within_scenario_ceiling(&self, scenario: RegressionScenario) -> bool {
        self.estimated_pss_mib <= scenario.ceiling_mib(self.arch) as f64
    }
}

// ---------------------------------------------------------------------------
// RamEngine
// ---------------------------------------------------------------------------

/// Stateful, headless-testable RAM pressure & lifecycle orchestrator composing
/// directly with [`omasium_core::BrowserState`] and [`omasium_engine::Engine`].
#[derive(Debug)]
pub struct RamEngine<S: SystemMemorySource> {
    source: S,
    policy: RamPolicy,
    pressure: PressureStateMachine,
    /// Tracks hidden `(ViewId, hidden_since)` pairs whose E4 GPU surface pool retirement
    /// directive has already been emitted; re-arms automatically on reveal + re-hide.
    retired_surface_pools: BTreeMap<TabId, (ViewId, Option<Duration>)>,
    /// Tracks freeze commands dispatched by [`RamEngine`] awaiting engine confirmation.
    in_flight_freezes: BTreeMap<TabId, (ViewId, u64)>,
    /// Explicit recent user interaction timestamps per tab.
    last_interaction: BTreeMap<TabId, Duration>,
    /// Most recent recorded lifecycle transition per tab for explainability.
    last_transitions: BTreeMap<TabId, LastTransitionRecord>,
    /// Last monotonic time a pressure-accelerated freeze or hibernation ran.
    last_pressure_action_at: Option<Duration>,
    last_sample: Option<SystemMemorySample>,
    last_headroom: Option<EffectiveHeadroom>,
    last_unresolved_pressure: bool,
}

impl<S: SystemMemorySource> RamEngine<S> {
    /// Construct a new [`RamEngine`] with an injectable telemetry source and resolved policy.
    #[must_use]
    pub fn new(source: S, policy: RamPolicy) -> Self {
        let pressure = PressureStateMachine::new(policy.pressure_thresholds.clone());
        Self {
            source,
            policy,
            pressure,
            retired_surface_pools: BTreeMap::new(),
            in_flight_freezes: BTreeMap::new(),
            last_interaction: BTreeMap::new(),
            last_transitions: BTreeMap::new(),
            last_pressure_action_at: None,
            last_sample: None,
            last_headroom: None,
            last_unresolved_pressure: false,
        }
    }

    /// Hard Phase 3 `E2` invariant: synthetic CDP `Memory.simulatePressureNotification`
    /// is unconditionally disabled.
    #[must_use]
    pub const fn allows_synthetic_cdp_pressure(&self) -> bool {
        let _ = self;
        SYNTHETIC_CDP_PRESSURE_ALLOWED
    }

    #[must_use]
    pub const fn source(&self) -> &S {
        &self.source
    }

    #[must_use]
    pub const fn policy(&self) -> &RamPolicy {
        &self.policy
    }

    /// Replace the active [`RamPolicy`] and update hysteresis thresholds without
    /// immediately closing or discarding any live tabs (`docs/memory.md` §6).
    pub fn set_policy(&mut self, policy: RamPolicy) {
        self.pressure
            .set_thresholds(policy.pressure_thresholds.clone());
        self.policy = policy;
    }

    #[must_use]
    pub const fn pressure_level(&self) -> PressureLevel {
        self.pressure.level()
    }

    #[must_use]
    pub const fn last_sample(&self) -> Option<&SystemMemorySample> {
        self.last_sample.as_ref()
    }

    #[must_use]
    pub const fn last_headroom(&self) -> Option<&EffectiveHeadroom> {
        self.last_headroom.as_ref()
    }

    /// Record an explicit user interaction on `tab_id` at monotonic time `now`,
    /// protecting it for `policy.interaction_grace_period`.
    pub fn record_user_interaction(&mut self, tab_id: TabId, now: Duration) {
        self.last_interaction.insert(tab_id, now);
    }

    /// Reset PSI cumulative baselines after system suspend (`docs/memory.md` §4.2).
    pub fn reset_after_suspend(&mut self, now: Duration) {
        self.pressure.reset_after_suspend(now);
        self.last_pressure_action_at = None;
    }

    /// Whether the owned GPU surface pool for `tab_id` has been retired (or no live view exists).
    #[must_use]
    pub fn is_surface_pool_retired(&self, state: &BrowserState, tab_id: TabId) -> bool {
        let Some(tab) = state.tab(tab_id) else {
            return true;
        };
        let Some(view_id) = tab.view_id else {
            return true;
        };
        if tab.tier().is_visible() {
            return false;
        }
        self.retired_surface_pools
            .get(&tab_id)
            .is_some_and(|&(vid, hidden_since)| {
                vid == view_id && hidden_since == tab.lifecycle.hidden_since
            })
    }

    /// Synchronize the composed [`omasium_core::MemoryPolicy`] into `BrowserState`.
    pub fn sync_policy_to_state(&self, state: &mut BrowserState) {
        if *state.memory_policy() != self.policy.core {
            state.set_memory_policy(self.policy.core.clone());
        }
    }

    /// Execute one bounded RAM telemetry, pressure evaluation, and ordered ladder tick.
    ///
    /// Does **not** silently drain unrelated engine events; call
    /// `state.process_engine_events(engine)` afterward or use [`Self::tick_and_process`].
    pub fn tick(
        &mut self,
        state: &mut BrowserState,
        engine: &mut dyn Engine,
    ) -> Result<RamTickReport, RamError> {
        let now = state.now_monotonic();
        self.sync_policy_to_state(state);
        self.reconcile_tracking(state, now);

        // 0. Sample host/cgroup/zram/PSI telemetry and evaluate hysteresis state machine.
        let sample = self.source.sample(now);
        let headroom = sample.effective_headroom();
        let pressure = self.pressure.evaluate(&sample, &headroom);
        let level = pressure.current_level;

        self.last_sample = Some(sample);
        self.last_headroom = Some(headroom.clone());

        let mut stages_executed = Vec::new();
        let mut directives = Vec::new();
        let mut freeze_requested = Vec::new();
        let mut hibernation_requested = Vec::new();
        let mut skipped_protected: Vec<(TabId, Vec<TabProtection>)> = Vec::new();
        let mut touched_this_tick: BTreeSet<TabId> = BTreeSet::new();

        // ---------------------------------------------------------------------
        // Stage 1: Ensure ALL hidden tabs (T2/T3) have retired GPU surface pools (E4)
        // ---------------------------------------------------------------------
        stages_executed.push(LadderStage::Stage1RetireHiddenSurfaces);
        let mut hidden_for_retire: Vec<(TabId, ViewId, Option<Duration>)> = state
            .tabs()
            .into_iter()
            .filter_map(|tab| {
                let vid = tab.view_id?;
                if matches!(
                    tab.tier(),
                    TabLifecycleTier::T2Hidden | TabLifecycleTier::T3Frozen
                ) {
                    Some((tab.id, vid, tab.lifecycle.hidden_since))
                } else {
                    None
                }
            })
            .collect();
        hidden_for_retire.sort_by_key(|&(id, _, _)| id);

        for (tab_id, view_id, hidden_since) in hidden_for_retire {
            let already_retired = self
                .retired_surface_pools
                .get(&tab_id)
                .is_some_and(|&(vid, hs)| vid == view_id && hs == hidden_since);
            if !already_retired {
                directives.push(RamDirective::RetireHiddenSurfacePool { tab_id, view_id });
                self.retired_surface_pools
                    .insert(tab_id, (view_id, hidden_since));
            }
        }

        // ---------------------------------------------------------------------
        // Stage 2: Emit bounded cache / thumbnail trim directives (Elevated+)
        // ---------------------------------------------------------------------
        let cache_budget = ProfileCacheBudget::for_machine_and_preset(
            self.policy.machine_ram_mib,
            self.policy.preset,
            false,
        );
        if self.policy.psi_reclaim_enabled && level >= PressureLevel::Elevated {
            stages_executed.push(LadderStage::Stage2TrimCaches);
            match level {
                PressureLevel::Normal => {}
                PressureLevel::Elevated => {
                    directives.push(RamDirective::PauseSpeculativePrewarms);
                    directives.push(RamDirective::TrimThumbnails {
                        target_max_bytes: cache_budget.thumbnail_lru_bytes / 2,
                    });
                    directives.push(RamDirective::TrimDecodedCaches {
                        level: CacheTrimLevel::Moderate,
                    });
                }
                PressureLevel::High => {
                    directives.push(RamDirective::DeferNewAgentWorkers);
                    directives.push(RamDirective::TrimThumbnails {
                        target_max_bytes: cache_budget.thumbnail_lru_bytes / 4,
                    });
                    directives.push(RamDirective::TrimDecodedCaches {
                        level: CacheTrimLevel::Aggressive,
                    });
                }
                PressureLevel::Critical => {
                    directives.push(RamDirective::DeferNewAgentWorkers);
                    directives.push(RamDirective::TrimThumbnails {
                        target_max_bytes: 0,
                    });
                    directives.push(RamDirective::TrimDecodedCaches {
                        level: CacheTrimLevel::Critical,
                    });
                }
            }
        }

        // Determine pressure action cooldown status (docs/memory.md §4.2: 2s window).
        let pressure_cooldown_active = level >= PressureLevel::Elevated
            && self.policy.psi_reclaim_enabled
            && self.last_pressure_action_at.is_some_and(|last| {
                now.saturating_sub(last) < self.policy.pressure_thresholds.action_cooldown
            });

        // ---------------------------------------------------------------------
        // Stage 3: Freeze eligible background tabs (T2 -> T3, LRU order, capped)
        // ---------------------------------------------------------------------
        let effective_freeze_after = self.effective_freeze_delay(level);
        let max_freezes = if level == PressureLevel::Elevated && self.policy.psi_reclaim_enabled {
            self.policy.max_freezes_per_tick.min(1)
        } else {
            self.policy.max_freezes_per_tick
        };

        let mut t2_candidates: Vec<(Duration, Duration, TabId)> = state
            .tabs()
            .into_iter()
            .filter(|tab| {
                tab.view_id.is_some()
                    && tab.tier() == TabLifecycleTier::T2Hidden
                    && tab.lifecycle.pending.is_none()
                    && !self.in_flight_freezes.contains_key(&tab.id)
            })
            .map(|tab| {
                (
                    tab.lifecycle.last_focused_at,
                    tab.lifecycle.hidden_since.unwrap_or(Duration::ZERO),
                    tab.id,
                )
            })
            .collect();
        t2_candidates.sort();

        if let Some(freeze_delay) = effective_freeze_after
            && !t2_candidates.is_empty()
        {
            stages_executed.push(LadderStage::Stage3FreezeBackground);
            for &(_, _, tab_id) in &t2_candidates {
                if freeze_requested.len() >= max_freezes {
                    break;
                }
                let Some(tab) = state.tab(tab_id) else {
                    continue;
                };
                let hidden_elapsed = tab
                    .lifecycle
                    .hidden_since
                    .map_or(Duration::ZERO, |since| now.saturating_sub(since));

                let timer_due = self
                    .policy
                    .core
                    .freeze_after
                    .is_some_and(|normal_after| hidden_elapsed >= normal_after);
                let pressure_due = level >= PressureLevel::Elevated
                    && self.policy.psi_reclaim_enabled
                    && !pressure_cooldown_active
                    && hidden_elapsed >= freeze_delay;

                if !timer_due && !pressure_due {
                    continue;
                }

                let blockers = self.tab_freeze_blockers(state, tab, now);
                if !blockers.is_empty() {
                    skipped_protected.push((tab_id, blockers));
                    continue;
                }

                let Some(view_id) = tab.view_id else {
                    continue;
                };
                let rev = tab.lifecycle.activity_revision;
                match engine.apply_lifecycle_op(
                    view_id,
                    TabLifecycleOp::SetWebLifecycleState {
                        state: WebLifecycleState::Frozen,
                        expected_revision: rev,
                    },
                ) {
                    Ok(()) => {
                        self.in_flight_freezes.insert(tab_id, (view_id, rev));
                        freeze_requested.push(tab_id);
                        touched_this_tick.insert(tab_id);
                        let transition_reason = if level >= PressureLevel::Elevated && !timer_due {
                            format!("frozen to T3 under {level} pressure (LRU)")
                        } else {
                            format!(
                                "frozen to T3 after {}s hidden (LRU)",
                                hidden_elapsed.as_secs()
                            )
                        };
                        self.last_transitions.insert(
                            tab_id,
                            LastTransitionRecord {
                                from_tier: TabLifecycleTier::T2Hidden,
                                to_tier: TabLifecycleTier::T3Frozen,
                                at_monotonic: now,
                                reason: transition_reason,
                            },
                        );
                    }
                    Err(EngineError::StaleActivityRevision { .. }) => {
                        // Activity revision raced ahead; skip safely without failing tick.
                    }
                    Err(err) => return Err(RamError::Engine(err)),
                }
            }
        }

        // ---------------------------------------------------------------------
        // Stage 4: Cooperatively hibernate oldest eligible tabs (T3 -> T4 via CloseBrowser(false))
        // ---------------------------------------------------------------------
        let pressure_hibernation_active = level >= PressureLevel::High
            && self.policy.psi_reclaim_enabled
            && self.policy.allow_pressure_hibernation
            && !pressure_cooldown_active;
        let policy_hibernation_active = self.policy.core.auto_hibernate_enabled;

        if pressure_hibernation_active || policy_hibernation_active {
            stages_executed.push(LadderStage::Stage4HibernateBackground);
            let mut live_human_count = state
                .tabs()
                .into_iter()
                .filter(|t| !t.is_private && t.view_id.is_some())
                .count();

            // Prefer already-frozen `T3Frozen` victims before `T2Hidden` (freeze-first model),
            // ranked strictly by LRU (`last_focused_at`, then `hidden_since`, then `tab.id`).
            let mut hib_candidates: Vec<(u8, Duration, Duration, TabId)> = state
                .tabs()
                .into_iter()
                .filter(|tab| {
                    tab.view_id.is_some()
                        && matches!(
                            tab.tier(),
                            TabLifecycleTier::T3Frozen | TabLifecycleTier::T2Hidden
                        )
                        && tab.lifecycle.pending.is_none()
                        && !touched_this_tick.contains(&tab.id)
                        && !self.in_flight_freezes.contains_key(&tab.id)
                })
                .map(|tab| {
                    let tier_rank = if tab.tier() == TabLifecycleTier::T3Frozen {
                        0u8
                    } else {
                        1u8
                    };
                    (
                        tier_rank,
                        tab.lifecycle.last_focused_at,
                        tab.lifecycle.hidden_since.unwrap_or(Duration::ZERO),
                        tab.id,
                    )
                })
                .collect();
            hib_candidates.sort();

            let has_frozen_candidate = hib_candidates.iter().any(|&(rank, ..)| rank == 0);

            for &(tier_rank, _, _, tab_id) in &hib_candidates {
                if hibernation_requested.len() >= self.policy.max_hibernations_per_tick {
                    break;
                }
                // Preserve strict freeze-before-hibernate ordering when Stage 3 just froze
                // tabs this tick and no settled `T3Frozen` victims exist yet.
                if tier_rank == 1 && !has_frozen_candidate && !freeze_requested.is_empty() {
                    break;
                }

                let Some(tab) = state.tab(tab_id) else {
                    continue;
                };
                let hidden_elapsed = tab
                    .lifecycle
                    .hidden_since
                    .map_or(Duration::ZERO, |since| now.saturating_sub(since));
                let timer_due = policy_hibernation_active
                    && self
                        .policy
                        .core
                        .hibernate_after
                        .is_some_and(|after| hidden_elapsed >= after);
                let cap_due = policy_hibernation_active
                    && !tab.is_private
                    && live_human_count > self.policy.max_active_renderers;

                if !pressure_hibernation_active && !timer_due && !cap_due {
                    continue;
                }

                let blockers = self.tab_hibernate_blockers(state, tab, now);
                if !blockers.is_empty() {
                    if !skipped_protected.iter().any(|(id, _)| *id == tab_id) {
                        skipped_protected.push((tab_id, blockers));
                    }
                    continue;
                }

                let from_tier = tab.tier();
                let is_private = tab.is_private;
                match state.hibernate_tab(tab_id, engine) {
                    Ok(()) => {
                        hibernation_requested.push(tab_id);
                        if !is_private {
                            live_human_count = live_human_count.saturating_sub(1);
                        }
                        let reason = if pressure_hibernation_active {
                            format!("cooperatively hibernated under {level} pressure (LRU)")
                        } else if cap_due {
                            format!(
                                "cooperatively hibernated to enforce max_active_renderers={}",
                                self.policy.max_active_renderers
                            )
                        } else {
                            format!(
                                "cooperatively hibernated after {}s hidden (LRU)",
                                hidden_elapsed.as_secs()
                            )
                        };
                        self.last_transitions.insert(
                            tab_id,
                            LastTransitionRecord {
                                from_tier,
                                to_tier: TabLifecycleTier::T4Hibernated,
                                at_monotonic: now,
                                reason,
                            },
                        );
                    }
                    Err(CoreError::TabProtected { reasons, .. }) => {
                        let mapped: Vec<TabProtection> =
                            reasons.into_iter().map(TabProtection::Core).collect();
                        if !skipped_protected.iter().any(|(id, _)| *id == tab_id) {
                            skipped_protected.push((tab_id, mapped));
                        }
                    }
                    Err(CoreError::Engine(EngineError::StaleActivityRevision { .. })) => {
                        // Revision raced ahead; skip safely.
                    }
                    Err(err) => return Err(RamError::Core(err)),
                }
            }
        }

        if level >= PressureLevel::Elevated
            && (!freeze_requested.is_empty() || !hibernation_requested.is_empty())
        {
            self.last_pressure_action_at = Some(now);
        }

        // ---------------------------------------------------------------------
        // Stage 5: Critical worker-slice trim & idle profile service release
        // ---------------------------------------------------------------------
        let mut unresolved_pressure = false;
        let mut unresolved_protected_count = 0usize;

        if level == PressureLevel::Critical && self.policy.psi_reclaim_enabled {
            stages_executed.push(LadderStage::Stage5CriticalWorkerAndProfileTrim);
            directives.push(RamDirective::TrimIdleAgentWorkers {
                idle_freeze_after: self.policy.agent_idle_freeze,
                idle_suspend_after: self.policy.agent_idle_suspend,
            });

            let live_profiles: BTreeSet<ProfileId> = state
                .tabs()
                .into_iter()
                .filter(|t| t.view_id.is_some())
                .map(|t| t.profile_id)
                .collect();
            let idle_profiles: Vec<ProfileId> = state
                .profiles()
                .into_iter()
                .map(|p| p.id)
                .filter(|pid| !live_profiles.contains(pid))
                .collect();
            directives.push(RamDirective::ReleaseIdleProfileServices {
                profile_ids: idle_profiles,
            });

            if freeze_requested.is_empty() && hibernation_requested.is_empty() {
                let protected_live = state
                    .tabs()
                    .into_iter()
                    .filter(|t| {
                        t.view_id.is_some()
                            && !self.tab_hibernate_blockers(state, t, now).is_empty()
                    })
                    .count();
                if protected_live > 0 {
                    unresolved_pressure = true;
                    unresolved_protected_count = protected_live;
                }
            }
        }

        self.last_unresolved_pressure = unresolved_pressure;

        Ok(RamTickReport {
            evaluated_at: now,
            pressure,
            headroom,
            stages_executed,
            directives,
            freeze_requested,
            hibernation_requested,
            skipped_protected,
            unresolved_pressure,
            unresolved_protected_count,
            cooldown_active: pressure_cooldown_active,
        })
    }

    /// Execute one complete tick cycle: drain pending engine events into `state`,
    /// run [`Self::tick`], drain newly emitted lifecycle events, and reconcile tracking.
    pub fn tick_and_process(
        &mut self,
        state: &mut BrowserState,
        engine: &mut dyn Engine,
    ) -> Result<(RamTickReport, EventProcessReport), RamError> {
        let mut pre_events = state.process_engine_events(engine)?;
        let report = self.tick(state, engine)?;
        let post_events = state.process_engine_events(engine)?;
        self.reconcile_tracking(state, state.now_monotonic());

        // Merge event reports for caller observability.
        pre_events
            .applied_commits
            .extend(post_events.applied_commits);
        pre_events.ignored_stale_events += post_events.ignored_stale_events;
        pre_events.frozen_tabs.extend(post_events.frozen_tabs);
        pre_events
            .hibernated_tabs
            .extend(post_events.hibernated_tabs);
        pre_events
            .aborted_hibernations
            .extend(post_events.aborted_hibernations);
        pre_events.crashed_tabs.extend(post_events.crashed_tabs);
        pre_events
            .compensating_thaws
            .extend(post_events.compensating_thaws);
        pre_events
            .reopened_after_close
            .extend(post_events.reopened_after_close);

        Ok((report, pre_events))
    }

    /// Activate and wake a tab (`T3 -> T0` instant thaw or `T4/T5 -> T0` restore),
    /// recording user interaction grace and returning restoration metadata.
    pub fn wake_and_activate_tab(
        &mut self,
        state: &mut BrowserState,
        tab_id: TabId,
        engine: &mut dyn Engine,
    ) -> Result<WakeRestoreOutcome, RamError> {
        let now = state.now_monotonic();
        let (from_tier, restore_url, zoom, scroll_y, had_record) = {
            let tab = state.tab(tab_id).ok_or(RamError::UnknownTab(tab_id))?;
            let (url, z, sy, has_rec) = match &tab.lifecycle.hibernate_record {
                Some(rec) => (rec.url.clone(), rec.zoom, rec.scroll_y, true),
                None => (
                    tab.current_url.clone(),
                    tab.lifecycle.zoom,
                    tab.lifecycle.scroll_y,
                    false,
                ),
            };
            (tab.tier(), url, z, sy, has_rec)
        };

        state.activate_tab(tab_id, engine)?;
        self.record_user_interaction(tab_id, now);
        self.retired_surface_pools.remove(&tab_id);
        self.in_flight_freezes.remove(&tab_id);

        let (to_tier, view_id) = {
            let tab = state.tab(tab_id).ok_or(RamError::UnknownTab(tab_id))?;
            (tab.tier(), tab.view_id)
        };
        let required_reload = from_tier.is_unloaded();

        if from_tier != to_tier {
            let reason = match from_tier {
                TabLifecycleTier::T3Frozen => {
                    "woken instantaneously from T3 Frozen on activation (zero reload)".to_owned()
                }
                TabLifecycleTier::T4Hibernated => {
                    "reopened from T4 Hibernated on activation with restore metadata".to_owned()
                }
                TabLifecycleTier::T5Cold => {
                    "materialized from T5 Cold metadata on first activation".to_owned()
                }
                _ => "activated by user".to_owned(),
            };
            self.last_transitions.insert(
                tab_id,
                LastTransitionRecord {
                    from_tier,
                    to_tier,
                    at_monotonic: now,
                    reason,
                },
            );
        }

        Ok(WakeRestoreOutcome {
            tab_id,
            from_tier,
            to_tier,
            view_id,
            restored_url: restore_url,
            restore_zoom: zoom,
            restore_scroll_y: scroll_y,
            had_hibernate_record: had_record,
            required_reload,
        })
    }

    /// Explain the current RAM tier, protection reasons, idle duration, next
    /// scheduled transition ETA, and reason for `tab_id` (`About` tab & CLI).
    pub fn explain_tab_memory(
        &self,
        state: &BrowserState,
        tab_id: TabId,
    ) -> Result<TabMemoryExplanation, RamError> {
        let now = state.now_monotonic();
        let tab = state.tab(tab_id).ok_or(RamError::UnknownTab(tab_id))?;
        let protections = self.tab_protections(state, tab, now);
        let freeze_blockers: Vec<TabProtection> = protections
            .iter()
            .filter(|p| p.blocks_freeze())
            .cloned()
            .collect();
        let hibernate_blockers: Vec<TabProtection> = protections
            .iter()
            .filter(|p| p.blocks_hibernate())
            .cloned()
            .collect();

        let tier = tab.tier();
        let idle_duration = if matches!(
            tier,
            TabLifecycleTier::T2Hidden | TabLifecycleTier::T3Frozen
        ) {
            tab.lifecycle
                .hidden_since
                .map(|since| now.saturating_sub(since))
        } else {
            None
        };
        let since_last_focus = now.saturating_sub(tab.lifecycle.last_focused_at);
        let gpu_surface_pool_retired = self.is_surface_pool_retired(state, tab_id);
        let next_transition = self.compute_next_transition(
            tier,
            idle_duration,
            &freeze_blockers,
            &hibernate_blockers,
        );
        let last_transition = self.last_transitions.get(&tab_id).cloned();

        let summary = build_explanation_summary(
            tier,
            &freeze_blockers,
            &hibernate_blockers,
            &next_transition,
            last_transition.as_ref(),
            tab.lifecycle.hibernate_record.is_some(),
        );

        Ok(TabMemoryExplanation {
            tab_id,
            url: tab.current_url.clone(),
            title: tab.title.clone(),
            tier,
            desired_tier: tab.lifecycle.desired,
            has_live_view: tab.view_id.is_some(),
            gpu_surface_pool_retired,
            protections,
            freeze_blockers,
            hibernate_blockers,
            idle_duration,
            since_last_focus,
            next_transition,
            last_transition,
            summary,
        })
    }

    /// Produce a complete owner-only memory status report (`omasium memory --json`).
    #[must_use]
    pub fn memory_status(&self, state: &BrowserState) -> BrowserMemoryStatus {
        let now = state.now_monotonic();
        let mut counts = TierCounts::default();
        let mut tabs = Vec::new();
        let mut all_tabs = state.tabs();
        all_tabs.sort_by_key(|t| t.id);

        for tab in all_tabs {
            counts.total_tabs += 1;
            if tab.view_id.is_some() {
                counts.live_views += 1;
                if !self.tab_hibernate_blockers(state, tab, now).is_empty() {
                    counts.protected_live_tabs += 1;
                }
            }
            match tab.tier() {
                TabLifecycleTier::T0Focused => counts.t0_focused += 1,
                TabLifecycleTier::T1VisibleUnfocused => counts.t1_visible_unfocused += 1,
                TabLifecycleTier::T2Hidden => counts.t2_hidden += 1,
                TabLifecycleTier::T3Frozen => counts.t3_frozen += 1,
                TabLifecycleTier::T4Hibernated => counts.t4_hibernated += 1,
                TabLifecycleTier::T5Cold => counts.t5_cold += 1,
            }
            if let Ok(exp) = self.explain_tab_memory(state, tab.id) {
                tabs.push(exp);
            }
        }

        BrowserMemoryStatus {
            pressure_level: self.pressure.level(),
            policy_preset: self.policy.preset,
            budget_mb: self.policy.budget_mb,
            max_active_renderers: self.policy.max_active_renderers,
            tier_counts: counts,
            headroom: self.last_headroom.clone(),
            unresolved_pressure: self.last_unresolved_pressure,
            synthetic_cdp_pressure_disabled: !SYNTHETIC_CDP_PRESSURE_ALLOWED,
            tabs,
        }
    }

    /// Compute full protection reasons for `tab`, combining `omasium-core` guards with
    /// RAM-engine guards (localhost dev origin, recent interaction grace, split panes,
    /// pinned `keep_awake`, and per-site config rules).
    #[must_use]
    pub fn tab_protections(
        &self,
        state: &BrowserState,
        tab: &Tab,
        now: Duration,
    ) -> Vec<TabProtection> {
        let mut reasons: Vec<TabProtection> = tab
            .protection_reasons(now, &self.policy.core)
            .into_iter()
            .map(TabProtection::Core)
            .collect();

        // Explicit visible split-pane protection marker.
        if tab.split_pair_id.is_some() && tab.tier().is_visible() {
            reasons.push(TabProtection::VisibleSplitPane);
        }

        // Pinned `keep_awake` blocks BOTH freeze and hibernate.
        if tab.is_pinned() && self.policy.protect_pinned == ProtectPinnedMode::KeepAwake {
            reasons.push(TabProtection::PinnedKeepAwake);
        }

        // Localhost / loopback development origin guard.
        if self.policy.protect_localhost_dev_origins && is_localhost_dev_origin(&tab.current_url) {
            reasons.push(TabProtection::LocalhostDevOrigin);
        }

        // Recent user interaction grace window (for hidden live tabs).
        if !tab.tier().is_visible()
            && tab.view_id.is_some()
            && !self.policy.interaction_grace_period.is_zero()
        {
            let last_touch = self
                .last_interaction
                .get(&tab.id)
                .copied()
                .map_or(tab.lifecycle.last_focused_at, |t| {
                    t.max(tab.lifecycle.last_focused_at)
                });
            let elapsed = now.saturating_sub(last_touch);
            if elapsed < self.policy.interaction_grace_period {
                let remaining = self
                    .policy
                    .interaction_grace_period
                    .saturating_sub(elapsed)
                    .as_secs()
                    .max(1);
                reasons.push(TabProtection::RecentUserInteraction {
                    remaining_secs: remaining,
                });
            }
        }

        // Per-site memory overrides from `OmasiumConfig::sites`.
        for (pattern, &site_policy) in &self.policy.site_policies {
            if site_policy != SiteMemoryPolicy::Default
                && site_pattern_matches_url(pattern, &tab.current_url)
            {
                reasons.push(TabProtection::SiteRule {
                    pattern: pattern.clone(),
                    policy: site_policy,
                });
            }
        }

        // Suppress unused-param warning if state gains future cross-tab checks.
        let _ = state;
        reasons
    }

    /// Evaluate protections that specifically block transitioning `tab` to `T3: Frozen`.
    #[must_use]
    pub fn tab_freeze_blockers(
        &self,
        state: &BrowserState,
        tab: &Tab,
        now: Duration,
    ) -> Vec<TabProtection> {
        self.tab_protections(state, tab, now)
            .into_iter()
            .filter(TabProtection::blocks_freeze)
            .collect()
    }

    /// Evaluate protections that block cooperative `T4: Hibernated` eviction.
    #[must_use]
    pub fn tab_hibernate_blockers(
        &self,
        state: &BrowserState,
        tab: &Tab,
        now: Duration,
    ) -> Vec<TabProtection> {
        self.tab_protections(state, tab, now)
            .into_iter()
            .filter(TabProtection::blocks_hibernate)
            .collect()
    }

    fn effective_freeze_delay(&self, level: PressureLevel) -> Option<Duration> {
        if !self.policy.psi_reclaim_enabled {
            return self.policy.core.freeze_after;
        }
        match level {
            PressureLevel::Normal => self.policy.core.freeze_after,
            PressureLevel::Elevated => {
                let cap = Duration::from_secs(60);
                Some(self.policy.core.freeze_after.map_or(cap, |d| d.min(cap)))
            }
            PressureLevel::High | PressureLevel::Critical => Some(Duration::ZERO),
        }
    }

    fn compute_next_transition(
        &self,
        tier: TabLifecycleTier,
        idle_duration: Option<Duration>,
        freeze_blockers: &[TabProtection],
        hibernate_blockers: &[TabProtection],
    ) -> Option<NextTransitionEta> {
        let idle = idle_duration?;
        let level = self.pressure.level();
        match tier {
            TabLifecycleTier::T2Hidden => {
                if freeze_blockers.is_empty()
                    && let Some(freeze_delay) = self.effective_freeze_delay(level)
                {
                    return Some(NextTransitionEta {
                        target_tier: TabLifecycleTier::T3Frozen,
                        transition: ScheduledTransition::FreezeToT3,
                        eta: freeze_delay.saturating_sub(idle),
                    });
                }
                None
            }
            TabLifecycleTier::T3Frozen => {
                if !hibernate_blockers.is_empty() {
                    return None;
                }
                if level >= PressureLevel::High
                    && self.policy.psi_reclaim_enabled
                    && self.policy.allow_pressure_hibernation
                {
                    return Some(NextTransitionEta {
                        target_tier: TabLifecycleTier::T4Hibernated,
                        transition: ScheduledTransition::HibernateToT4,
                        eta: Duration::ZERO,
                    });
                }
                if self.policy.core.auto_hibernate_enabled
                    && let Some(hib_after) = self.policy.core.hibernate_after
                {
                    return Some(NextTransitionEta {
                        target_tier: TabLifecycleTier::T4Hibernated,
                        transition: ScheduledTransition::HibernateToT4,
                        eta: hib_after.saturating_sub(idle),
                    });
                }
                None
            }
            TabLifecycleTier::T0Focused
            | TabLifecycleTier::T1VisibleUnfocused
            | TabLifecycleTier::T4Hibernated
            | TabLifecycleTier::T5Cold => None,
        }
    }

    fn reconcile_tracking(&mut self, state: &BrowserState, now: Duration) {
        let live_ids: BTreeSet<TabId> = state.tabs().into_iter().map(|t| t.id).collect();
        self.retired_surface_pools
            .retain(|id, _| live_ids.contains(id));
        self.last_interaction.retain(|id, _| live_ids.contains(id));
        self.last_transitions.retain(|id, _| live_ids.contains(id));

        // Clear retired surface records for tabs that became visible or unloaded.
        for tab in state.tabs() {
            if tab.tier().is_visible() || tab.view_id.is_none() {
                self.retired_surface_pools.remove(&tab.id);
            }
        }

        // Clear settled or invalidated in-flight freeze records.
        let stale_freezes: Vec<TabId> = self
            .in_flight_freezes
            .iter()
            .filter_map(|(&tab_id, &(vid, rev))| {
                let Some(tab) = state.tab(tab_id) else {
                    return Some(tab_id);
                };
                if tab.tier() != TabLifecycleTier::T2Hidden
                    || tab.view_id != Some(vid)
                    || tab.lifecycle.activity_revision != rev
                {
                    Some(tab_id)
                } else {
                    None
                }
            })
            .collect();
        for tab_id in stale_freezes {
            self.in_flight_freezes.remove(&tab_id);
        }
        let _ = now;
    }
}

fn build_explanation_summary(
    tier: TabLifecycleTier,
    freeze_blockers: &[TabProtection],
    hibernate_blockers: &[TabProtection],
    next_transition: &Option<NextTransitionEta>,
    last_transition: Option<&LastTransitionRecord>,
    has_hibernate_record: bool,
) -> String {
    let join_labels = |list: &[TabProtection]| -> String {
        list.iter()
            .map(TabProtection::human_label)
            .collect::<Vec<_>>()
            .join(", ")
    };

    match tier {
        TabLifecycleTier::T0Focused => {
            "Active focused tab (T0); kept live and presented".to_owned()
        }
        TabLifecycleTier::T1VisibleUnfocused => {
            if freeze_blockers
                .iter()
                .any(|p| matches!(p, TabProtection::VisibleSplitPane))
            {
                "Visible unfocused split pane (T1); kept live alongside focused sibling".to_owned()
            } else {
                "Visible unfocused tab (T1); kept live and presented".to_owned()
            }
        }
        TabLifecycleTier::T2Hidden => {
            if !freeze_blockers.is_empty() {
                format!("Kept awake in T2 Hidden: {}", join_labels(freeze_blockers))
            } else if let Some(next) = next_transition {
                format!(
                    "Hidden live tab (T2, GPU pool retired); scheduled to freeze to T3 in {}s",
                    next.eta.as_secs()
                )
            } else {
                "Hidden live tab (T2, GPU pool retired); automatic freeze disabled".to_owned()
            }
        }
        TabLifecycleTier::T3Frozen => {
            if !hibernate_blockers.is_empty() {
                format!(
                    "Frozen (T3) for instant wake; protected from hibernation: {}",
                    join_labels(hibernate_blockers)
                )
            } else if let Some(next) = next_transition {
                format!(
                    "Frozen (T3) for instant wake; eligible for T4 hibernation in {}s",
                    next.eta.as_secs()
                )
            } else if let Some(last) = last_transition {
                format!(
                    "Frozen (T3) for instant wake ({}); auto-hibernation inactive",
                    last.reason
                )
            } else {
                "Frozen (T3) for instant wake; automatic hibernation off under Normal pressure"
                    .to_owned()
            }
        }
        TabLifecycleTier::T4Hibernated => {
            if let Some(last) = last_transition {
                format!(
                    "Hibernated (T4, 0 renderers, restore_record={has_hibernate_record}): {}",
                    last.reason
                )
            } else {
                format!(
                    "Hibernated (T4, 0 renderers, restore_record={has_hibernate_record}); wakes on activation"
                )
            }
        }
        TabLifecycleTier::T5Cold => {
            "Cold metadata-only tab (T5, 0 renderers); materializes on first activation".to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbids_synthetic_cdp_pressure_and_forced_v8_purge() {
        const { assert!(!SYNTHETIC_CDP_PRESSURE_ALLOWED) };
        assert!(validate_cdp_method("Memory.simulatePressureNotification").is_err());
        assert!(validate_cdp_method("Memory.forciblyPurgeJavaScriptMemory").is_err());
        assert!(validate_cdp_method("Page.setWebLifecycleState").is_ok());
    }

    #[test]
    fn identifies_localhost_and_loopback_dev_origins() {
        assert!(is_localhost_dev_origin("http://localhost:3000/app"));
        assert!(is_localhost_dev_origin("http://127.0.0.1:8080/api"));
        assert!(is_localhost_dev_origin("http://[::1]:5173/"));
        assert!(is_localhost_dev_origin("http://admin.localhost:4000/"));
        assert!(is_localhost_dev_origin("http://0.0.0.0:9000/"));
        assert!(!is_localhost_dev_origin("https://github.com/bowerbird-si"));
        assert!(!is_localhost_dev_origin("https://omasium.dev/docs"));
        assert!(!is_localhost_dev_origin("omasium://journal/"));
    }
}
