//! Memory pressure state machine with hysteresis (`docs/memory.md` §4.2) and
//! preset/config policy resolution (`docs/memory.md` §6 & §7).
//!
//! Maps `omasium-config`'s [`MemoryConfig`] and user presets (`Light`,
//! `Balanced`, `Performance`, `Custom`) plus explicit overrides into a concrete
//! [`RamPolicy`] composing directly with [`omasium_core::MemoryPolicy`].

use crate::telemetry::{EffectiveHeadroom, PsiMemorySample, SystemMemorySample};
use omasium_config::{MemoryConfig, OmasiumConfig, ProtectPinnedMode, SiteMemoryPolicy};
use omasium_core::MemoryPolicy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

/// Hard invariant per Phase 3 `E2` NO-GO (`docs/phase-3-ram-probes.md` §5):
/// synthetic Chromium CDP `Memory.simulatePressureNotification` reclaimed
/// `0.00 MiB` of `Pss_Anon` while faulting `+18 MiB` of `Pss_File` and MUST
/// NEVER be emitted in production.
pub const SYNTHETIC_CDP_PRESSURE_ALLOWED: bool = false;

/// Four-tier Linux memory pressure classification (`docs/memory.md` §4.2).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PressureLevel {
    /// `P0`: Normal headroom and low PSI stall rate.
    #[default]
    Normal,
    /// `P1`: Elevated pressure (`some >= 7%` or headroom `< 15%`).
    Elevated,
    /// `P2`: High pressure (`some >= 15%`, `full >= 3%`, or headroom `< 8%`).
    High,
    /// `P3`: Critical pressure (`full >= 10%` or headroom `< 4%`).
    Critical,
}

impl PressureLevel {
    /// Short protocol tier label (`P0`–`P3`).
    #[must_use]
    pub const fn tier_code(self) -> &'static str {
        match self {
            Self::Normal => "P0",
            Self::Elevated => "P1",
            Self::High => "P2",
            Self::Critical => "P3",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Elevated => "elevated",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }

    /// Step down strictly one tier (`Critical -> High -> Elevated -> Normal`).
    #[must_use]
    pub const fn step_down(self) -> Self {
        match self {
            Self::Normal | Self::Elevated => Self::Normal,
            Self::High => Self::Elevated,
            Self::Critical => Self::High,
        }
    }
}

impl fmt::Display for PressureLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.tier_code(), self.as_str())
    }
}

/// Hysteresis enter/exit thresholds and anti-flap dwell timers (`docs/memory.md` §4.2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PressureThresholds {
    /// Enter `Elevated` when effective headroom falls below this ratio (default `0.15`).
    pub elevated_enter_avail_ratio: f64,
    /// Enter `High` when effective headroom falls below this ratio (default `0.08`).
    pub high_enter_avail_ratio: f64,
    /// Enter `Critical` when effective headroom falls below this ratio (default `0.04`).
    pub critical_enter_avail_ratio: f64,
    /// Additional headroom margin required to step down from any escalated tier (default `0.03`).
    pub headroom_exit_hysteresis_ratio: f64,

    /// Enter `Elevated` when PSI `some` percentage >= threshold (default `7.0%`, i.e. 140ms / 2s).
    pub elevated_enter_psi_some_pct: f64,
    /// Enter `High` when PSI `some` percentage >= threshold (default `15.0%`, i.e. 300ms / 2s).
    pub high_enter_psi_some_pct: f64,
    /// Enter `High` when PSI `full` percentage >= threshold (default `3.0%`, i.e. 60ms / 2s).
    pub high_enter_psi_full_pct: f64,
    /// Enter `Critical` when PSI `full` percentage >= threshold (default `10.0%`, i.e. 200ms / 2s).
    pub critical_enter_psi_full_pct: f64,

    /// Exit `Elevated` only once PSI `some` drops below this percentage (default `3.5%`).
    pub elevated_exit_psi_some_pct: f64,
    /// Exit `High` only once PSI `some` drops below this percentage (default `8.0%`).
    pub high_exit_psi_some_pct: f64,
    /// Exit `High` only once PSI `full` drops below this percentage (default `1.5%`).
    pub high_exit_psi_full_pct: f64,
    /// Exit `Critical` only once PSI `full` drops below this percentage (default `5.0%`).
    pub critical_exit_psi_full_pct: f64,

    /// Number of consecutive qualifying samples required to escalate (default `2`),
    /// preventing brief transient PSI or allocation spikes from flapping state.
    pub escalate_consecutive_samples: u32,
    /// When `true`, catastrophic physical exhaustion (`avail < critical_enter_avail_ratio`)
    /// escalates directly to `Critical` without waiting for a second sample (§4.2).
    pub immediate_critical_on_avail_floor: bool,
    /// Minimum continuous dwell time below exit thresholds before stepping down one tier
    /// (default `30s` per `docs/memory.md` §4.2).
    pub min_dwell_before_step_down: Duration,
    /// Minimum cooldown between pressure-driven expensive eviction actions (default `2s`).
    pub action_cooldown: Duration,
}

impl Default for PressureThresholds {
    fn default() -> Self {
        Self {
            elevated_enter_avail_ratio: 0.15,
            high_enter_avail_ratio: 0.08,
            critical_enter_avail_ratio: 0.04,
            headroom_exit_hysteresis_ratio: 0.03,
            elevated_enter_psi_some_pct: 7.0,
            high_enter_psi_some_pct: 15.0,
            high_enter_psi_full_pct: 3.0,
            critical_enter_psi_full_pct: 10.0,
            elevated_exit_psi_some_pct: 3.5,
            high_exit_psi_some_pct: 8.0,
            high_exit_psi_full_pct: 1.5,
            critical_exit_psi_full_pct: 5.0,
            escalate_consecutive_samples: 2,
            immediate_critical_on_avail_floor: true,
            min_dwell_before_step_down: Duration::from_secs(30),
            action_cooldown: Duration::from_secs(2),
        }
    }
}

/// Outcome returned by [`PressureStateMachine::evaluate`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PressureEvaluation {
    pub previous_level: PressureLevel,
    pub current_level: PressureLevel,
    /// Instantaneous raw level triggered by the latest sample before hysteresis/dwell filtering.
    pub raw_sample_level: PressureLevel,
    pub changed: bool,
    /// Effective `some` PSI percentage considered (max of `avg10` and monotonic window delta).
    pub effective_psi_some_pct: f64,
    /// Effective `full` PSI percentage considered (max of `avg10` and monotonic window delta).
    pub effective_psi_full_pct: f64,
    /// Effective available ratio considered (`0.0..=1.0`).
    pub effective_available_ratio: f64,
    /// Whether the machine is constrained by a local cgroup limit rather than global RAM.
    pub cgroup_constrained: bool,
    pub reason: String,
}

/// Stateful hysteresis pressure tracker preventing transient spike oscillation.
#[derive(Clone, Debug)]
pub struct PressureStateMachine {
    thresholds: PressureThresholds,
    level: PressureLevel,
    entered_level_at: Duration,
    below_exit_since: Option<Duration>,
    pending_escalation: Option<(PressureLevel, u32)>,
    last_host_psi: Option<(Duration, PsiMemorySample)>,
    last_cgroup_psi: Option<(Duration, PsiMemorySample)>,
}

impl Default for PressureStateMachine {
    fn default() -> Self {
        Self::new(PressureThresholds::default())
    }
}

impl PressureStateMachine {
    #[must_use]
    pub const fn new(thresholds: PressureThresholds) -> Self {
        Self {
            thresholds,
            level: PressureLevel::Normal,
            entered_level_at: Duration::ZERO,
            below_exit_since: None,
            pending_escalation: None,
            last_host_psi: None,
            last_cgroup_psi: None,
        }
    }

    #[must_use]
    pub const fn level(&self) -> PressureLevel {
        self.level
    }

    #[must_use]
    pub const fn thresholds(&self) -> &PressureThresholds {
        &self.thresholds
    }

    pub fn set_thresholds(&mut self, thresholds: PressureThresholds) {
        self.thresholds = thresholds;
    }

    /// Reset cumulative PSI baselines and pending counters after system suspend
    /// (`docs/memory.md` §4.2: "Reset baselines after suspend").
    pub fn reset_after_suspend(&mut self, now: Duration) {
        self.last_host_psi = None;
        self.last_cgroup_psi = None;
        self.pending_escalation = None;
        self.below_exit_since = None;
        self.entered_level_at = now;
    }

    /// Evaluate a new telemetry sample and advance the hysteresis state machine.
    pub fn evaluate(
        &mut self,
        sample: &SystemMemorySample,
        headroom: &EffectiveHeadroom,
    ) -> PressureEvaluation {
        let now = sample.sampled_at_monotonic;
        let previous_level = self.level;

        // Combine avg10 and monotonic cumulative-stall delta percentages.
        let mut psi_some_pct = headroom.psi_some_avg10;
        let mut psi_full_pct = headroom.psi_full_avg10;

        if let Some(cur_host) = sample.host_psi {
            if let Some((prev_t, prev_psi)) = self.last_host_psi {
                let dt = now.saturating_sub(prev_t);
                if !dt.is_zero() {
                    let delta = cur_host.delta_since(&prev_psi, dt);
                    psi_some_pct = psi_some_pct.max(delta.some_pct);
                    psi_full_pct = psi_full_pct.max(delta.full_pct);
                }
            }
            self.last_host_psi = Some((now, cur_host));
        }

        if let Some(cur_cg) = sample.cgroup.as_ref().and_then(|c| c.pressure) {
            if let Some((prev_t, prev_psi)) = self.last_cgroup_psi {
                let dt = now.saturating_sub(prev_t);
                if !dt.is_zero() {
                    let delta = cur_cg.delta_since(&prev_psi, dt);
                    psi_some_pct = psi_some_pct.max(delta.some_pct);
                    psi_full_pct = psi_full_pct.max(delta.full_pct);
                }
            }
            self.last_cgroup_psi = Some((now, cur_cg));
        }

        let has_mem_ratio =
            headroom.mem_total_bytes > 0 || headroom.cgroup_headroom_ratio.is_some();
        let avail_ratio = headroom.effective_available_ratio;
        let raw_level =
            self.classify_enter_level(has_mem_ratio, avail_ratio, psi_some_pct, psi_full_pct);

        let reason: String;
        if raw_level > self.level {
            self.below_exit_since = None;
            let immediate_critical = raw_level == PressureLevel::Critical
                && self.thresholds.immediate_critical_on_avail_floor
                && has_mem_ratio
                && avail_ratio < self.thresholds.critical_enter_avail_ratio;
            let required_samples = self.thresholds.escalate_consecutive_samples.max(1);

            if immediate_critical {
                self.level = PressureLevel::Critical;
                self.entered_level_at = now;
                self.pending_escalation = None;
                reason = format!(
                    "immediate critical escalation: effective headroom {:.1}% < {:.1}%",
                    avail_ratio * 100.0,
                    self.thresholds.critical_enter_avail_ratio * 100.0
                );
            } else {
                let (next_target, next_count) = match self.pending_escalation {
                    Some((prev_target, prev_count)) => {
                        (prev_target.min(raw_level), prev_count.saturating_add(1))
                    }
                    None => (raw_level, 1),
                };
                if next_count >= required_samples {
                    self.level = next_target;
                    self.entered_level_at = now;
                    self.pending_escalation = None;
                    reason = format!(
                        "escalated {} -> {} after {} consecutive samples (avail={:.1}%, some={:.1}%, full={:.1}%)",
                        previous_level.tier_code(),
                        self.level.tier_code(),
                        next_count,
                        avail_ratio * 100.0,
                        psi_some_pct,
                        psi_full_pct
                    );
                } else {
                    self.pending_escalation = Some((next_target, next_count));
                    reason = format!(
                        "transient {} spike observed ({}/{required_samples} samples); holding {}",
                        raw_level.tier_code(),
                        next_count,
                        self.level.tier_code()
                    );
                }
            }
        } else {
            self.pending_escalation = None;
            if self.level == PressureLevel::Normal {
                self.below_exit_since = None;
                reason = format!(
                    "steady {} (avail={:.1}%, some={:.1}%, full={:.1}%)",
                    self.level.tier_code(),
                    avail_ratio * 100.0,
                    psi_some_pct,
                    psi_full_pct
                );
            } else if self.meets_exit_criteria(
                self.level,
                has_mem_ratio,
                avail_ratio,
                psi_some_pct,
                psi_full_pct,
            ) {
                let below_since = *self.below_exit_since.get_or_insert(now);
                let dwell_in_tier = now.saturating_sub(self.entered_level_at);
                let dwell_below_exit = now.saturating_sub(below_since);
                let required_dwell = self.thresholds.min_dwell_before_step_down;
                if dwell_in_tier >= required_dwell && dwell_below_exit >= required_dwell {
                    self.level = self.level.step_down();
                    self.entered_level_at = now;
                    self.below_exit_since = None;
                    reason = format!(
                        "stepped down {} -> {} after {}s sustained recovery",
                        previous_level.tier_code(),
                        self.level.tier_code(),
                        dwell_below_exit.as_secs()
                    );
                } else {
                    let remaining = required_dwell
                        .saturating_sub(dwell_in_tier.min(dwell_below_exit))
                        .as_secs();
                    reason = format!(
                        "recovering in {}; {}s dwell remaining before step-down",
                        self.level.tier_code(),
                        remaining
                    );
                }
            } else {
                // Inside hysteresis deadband: hold current tier without oscillation.
                self.below_exit_since = None;
                reason = format!(
                    "holding {} inside hysteresis band (avail={:.1}%, some={:.1}%, full={:.1}%)",
                    self.level.tier_code(),
                    avail_ratio * 100.0,
                    psi_some_pct,
                    psi_full_pct
                );
            }
        }

        PressureEvaluation {
            previous_level,
            current_level: self.level,
            raw_sample_level: raw_level,
            changed: previous_level != self.level,
            effective_psi_some_pct: psi_some_pct,
            effective_psi_full_pct: psi_full_pct,
            effective_available_ratio: avail_ratio,
            cgroup_constrained: headroom.cgroup_constrained,
            reason,
        }
    }

    fn classify_enter_level(
        &self,
        has_mem_ratio: bool,
        avail_ratio: f64,
        psi_some_pct: f64,
        psi_full_pct: f64,
    ) -> PressureLevel {
        let t = &self.thresholds;
        if (has_mem_ratio && avail_ratio < t.critical_enter_avail_ratio)
            || psi_full_pct >= t.critical_enter_psi_full_pct
        {
            PressureLevel::Critical
        } else if (has_mem_ratio && avail_ratio < t.high_enter_avail_ratio)
            || psi_some_pct >= t.high_enter_psi_some_pct
            || psi_full_pct >= t.high_enter_psi_full_pct
        {
            PressureLevel::High
        } else if (has_mem_ratio && avail_ratio < t.elevated_enter_avail_ratio)
            || psi_some_pct >= t.elevated_enter_psi_some_pct
        {
            PressureLevel::Elevated
        } else {
            PressureLevel::Normal
        }
    }

    fn meets_exit_criteria(
        &self,
        level: PressureLevel,
        has_mem_ratio: bool,
        avail_ratio: f64,
        psi_some_pct: f64,
        psi_full_pct: f64,
    ) -> bool {
        let t = &self.thresholds;
        let h = t.headroom_exit_hysteresis_ratio;
        match level {
            PressureLevel::Normal => true,
            PressureLevel::Elevated => {
                (!has_mem_ratio || avail_ratio >= t.elevated_enter_avail_ratio + h)
                    && psi_some_pct < t.elevated_exit_psi_some_pct
                    && psi_full_pct < t.high_exit_psi_full_pct
            }
            PressureLevel::High => {
                (!has_mem_ratio || avail_ratio >= t.high_enter_avail_ratio + h)
                    && psi_some_pct < t.high_exit_psi_some_pct
                    && psi_full_pct < t.high_exit_psi_full_pct
            }
            PressureLevel::Critical => {
                (!has_mem_ratio || avail_ratio >= t.critical_enter_avail_ratio + h)
                    && psi_full_pct < t.critical_exit_psi_full_pct
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Memory Presets & Concrete Policy Resolution
// ---------------------------------------------------------------------------

/// High-level RAM management preset (`Light`, `Balanced`, `Performance`, `Custom`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPreset {
    /// Aggressive reclamation suited to constrained 8 GiB hosts.
    Light,
    /// Default balanced preset tuned for 16 GiB Asahi ARM64 & desktop Linux laptops.
    #[default]
    Balanced,
    /// Generous live-tab headroom suited to 32 GiB+ workstations.
    Performance,
    /// Fully user-customized policy driven by [`MemoryConfig`] and [`RamPolicyOverrides`].
    Custom,
}

impl MemoryPreset {
    /// Recommend a default preset given physical machine RAM in MiB.
    #[must_use]
    pub const fn recommended_for_ram_mib(machine_ram_mib: u64) -> Self {
        if machine_ram_mib <= 10 * 1024 {
            Self::Light
        } else if machine_ram_mib <= 24 * 1024 {
            Self::Balanced
        } else {
            Self::Performance
        }
    }
}

/// Optional explicit policy overrides layered on top of a preset and [`MemoryConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RamPolicyOverrides {
    /// Explicit human browser soft PSS budget in MiB.
    pub budget_mb: Option<u64>,
    /// Explicit soft cap on live human renderers (`core.max_live_tabs`).
    pub max_active_renderers: Option<usize>,
    /// Explicit override for `freeze_after` (`Some(Some(secs))` or `Some(None)` to disable).
    pub freeze_after_secs: Option<Option<u64>>,
    /// Explicit override for `hibernate_after` (`Some(Some(secs))` or `Some(None)` to disable).
    pub hibernate_after_secs: Option<Option<u64>>,
    /// Explicit toggle for time/cap-based automatic hibernation under Normal pressure.
    pub auto_hibernate_enabled: Option<bool>,
    /// Explicit toggle for pressure-driven hibernation under High/Critical pressure.
    pub allow_pressure_hibernation: Option<bool>,
    /// Per-tick freeze cap.
    pub max_freezes_per_tick: Option<usize>,
    /// Per-tick cooperative hibernation cap.
    pub max_hibernations_per_tick: Option<usize>,
    /// Recent user interaction grace window in seconds.
    pub interaction_grace_secs: Option<u64>,
    /// Protect localhost / loopback development servers from freeze & hibernate.
    pub protect_localhost: Option<bool>,
}

/// Concrete resolved RAM engine policy composing directly with [`omasium_core::MemoryPolicy`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RamPolicy {
    pub preset: MemoryPreset,
    /// Core tab lifecycle policy passed directly to `omasium_core::BrowserState`.
    pub core: MemoryPolicy,
    /// Soft human browser PSS budget in MiB scaled to machine RAM and preset.
    pub budget_mb: u64,
    /// Target maximum live human renderers (mirrors `core.max_live_tabs`).
    pub max_active_renderers: usize,
    /// Machine physical RAM in MiB used to scale budgets.
    pub machine_ram_mib: u64,
    /// Restore background session tabs lazily as `T5: Cold` metadata.
    pub lazy_session_restore: bool,
    /// Pinned-tab protection mode from `omasium-config`.
    pub protect_pinned: ProtectPinnedMode,
    /// Enable Linux PSI pressure ladder actions.
    pub psi_reclaim_enabled: bool,
    /// Allow High/Critical pressure ladder to hibernate eligible unprotected tabs.
    pub allow_pressure_hibernation: bool,
    /// Optional delegated worker-leaf proactive reclaim (`false` by default per §4.3).
    pub zram_proactive_reclaim_enabled: bool,
    /// External agent worker idle freeze timeout.
    pub agent_idle_freeze: Option<Duration>,
    /// External agent worker idle suspension timeout.
    pub agent_idle_suspend: Option<Duration>,
    /// Recent user interaction grace window protecting recently focused tabs.
    pub interaction_grace_period: Duration,
    /// Protect `localhost` / loopback development origins from freeze and hibernation.
    pub protect_localhost_dev_origins: bool,
    /// Maximum background tabs frozen in a single engine tick.
    pub max_freezes_per_tick: usize,
    /// Maximum background tabs cooperatively hibernated in a single engine tick.
    pub max_hibernations_per_tick: usize,
    /// Hysteresis enter/exit thresholds and dwell timers.
    pub pressure_thresholds: PressureThresholds,
    /// Per-site memory overrides extracted from `OmasiumConfig::sites`.
    pub site_policies: BTreeMap<String, SiteMemoryPolicy>,
}

impl Default for RamPolicy {
    fn default() -> Self {
        Self::from_preset(MemoryPreset::Balanced, 16 * 1024)
    }
}

impl RamPolicy {
    /// Construct a concrete [`RamPolicy`] from a [`MemoryPreset`] and physical machine RAM (MiB).
    #[must_use]
    pub fn from_preset(preset: MemoryPreset, machine_ram_mib: u64) -> Self {
        let ram = machine_ram_mib.max(2048);
        match preset {
            MemoryPreset::Light => {
                let budget_mb = (ram.saturating_mul(10) / 100).clamp(640, 1024);
                let max_renderers = 8;
                Self {
                    preset,
                    core: MemoryPolicy {
                        freeze_after: Some(Duration::from_secs(120)),
                        auto_hibernate_enabled: true,
                        hibernate_after: Some(Duration::from_secs(900)),
                        max_live_tabs: max_renderers,
                        protect_pinned_from_hibernate: true,
                        media_grace_period: Duration::from_secs(30),
                    },
                    budget_mb,
                    max_active_renderers: max_renderers,
                    machine_ram_mib: ram,
                    lazy_session_restore: true,
                    protect_pinned: ProtectPinnedMode::FreezeOnly,
                    psi_reclaim_enabled: true,
                    allow_pressure_hibernation: true,
                    zram_proactive_reclaim_enabled: false,
                    agent_idle_freeze: Some(Duration::from_secs(90)),
                    agent_idle_suspend: Some(Duration::from_secs(600)),
                    interaction_grace_period: Duration::from_secs(45),
                    protect_localhost_dev_origins: true,
                    max_freezes_per_tick: 2,
                    max_hibernations_per_tick: 1,
                    pressure_thresholds: PressureThresholds::default(),
                    site_policies: BTreeMap::new(),
                }
            }
            MemoryPreset::Balanced | MemoryPreset::Custom => {
                // Targets docs/memory.md §7.1 50-visited Asahi ceiling (1,350 MiB) on 16 GiB.
                let budget_mb = (ram.saturating_mul(85) / 1000).clamp(900, 1_350);
                let max_renderers = 16;
                Self {
                    preset,
                    core: MemoryPolicy {
                        freeze_after: Some(Duration::from_secs(300)),
                        auto_hibernate_enabled: false,
                        hibernate_after: Some(Duration::from_secs(1800)),
                        max_live_tabs: max_renderers,
                        protect_pinned_from_hibernate: true,
                        media_grace_period: Duration::from_secs(30),
                    },
                    budget_mb,
                    max_active_renderers: max_renderers,
                    machine_ram_mib: ram,
                    lazy_session_restore: true,
                    protect_pinned: ProtectPinnedMode::FreezeOnly,
                    psi_reclaim_enabled: true,
                    allow_pressure_hibernation: true,
                    zram_proactive_reclaim_enabled: false,
                    agent_idle_freeze: Some(Duration::from_secs(120)),
                    agent_idle_suspend: Some(Duration::from_secs(900)),
                    interaction_grace_period: Duration::from_secs(60),
                    protect_localhost_dev_origins: true,
                    max_freezes_per_tick: 2,
                    max_hibernations_per_tick: 1,
                    pressure_thresholds: PressureThresholds::default(),
                    site_policies: BTreeMap::new(),
                }
            }
            MemoryPreset::Performance => {
                let budget_mb = (ram.saturating_mul(75) / 1000).clamp(1_600, 2_400);
                let max_renderers = 24;
                Self {
                    preset,
                    core: MemoryPolicy {
                        freeze_after: Some(Duration::from_secs(600)),
                        auto_hibernate_enabled: false,
                        hibernate_after: Some(Duration::from_secs(3600)),
                        max_live_tabs: max_renderers,
                        protect_pinned_from_hibernate: true,
                        media_grace_period: Duration::from_secs(45),
                    },
                    budget_mb,
                    max_active_renderers: max_renderers,
                    machine_ram_mib: ram,
                    lazy_session_restore: true,
                    protect_pinned: ProtectPinnedMode::FreezeOnly,
                    psi_reclaim_enabled: true,
                    allow_pressure_hibernation: true,
                    zram_proactive_reclaim_enabled: false,
                    agent_idle_freeze: Some(Duration::from_secs(180)),
                    agent_idle_suspend: Some(Duration::from_secs(1200)),
                    interaction_grace_period: Duration::from_secs(120),
                    protect_localhost_dev_origins: true,
                    max_freezes_per_tick: 1,
                    max_hibernations_per_tick: 1,
                    pressure_thresholds: PressureThresholds::default(),
                    site_policies: BTreeMap::new(),
                }
            }
        }
    }

    /// Map `omasium-config`'s [`MemoryConfig`], a [`MemoryPreset`], physical RAM,
    /// and explicit [`RamPolicyOverrides`] into a concrete [`RamPolicy`].
    #[must_use]
    pub fn from_config(
        config: &MemoryConfig,
        preset: MemoryPreset,
        machine_ram_mib: u64,
        overrides: &RamPolicyOverrides,
    ) -> Self {
        let mut policy = Self::from_preset(preset, machine_ram_mib);
        let default_cfg = MemoryConfig::default();

        policy.lazy_session_restore = config.lazy_session_restore;
        policy.protect_pinned = config.protect_pinned;
        policy.psi_reclaim_enabled = config.psi_reclaim;
        policy.zram_proactive_reclaim_enabled = config.zram_proactive_reclaim;
        policy.agent_idle_freeze = config.agents.idle_freeze_sec.map(Duration::from_secs);
        policy.agent_idle_suspend = config.agents.idle_suspend_sec.map(Duration::from_secs);

        // Apply `MemoryConfig` timers/caps unconditionally for `Custom`, or whenever
        // the user explicitly customized a field away from `MemoryConfig::default()`.
        let is_custom = preset == MemoryPreset::Custom;
        if is_custom || config.freeze_after_sec != default_cfg.freeze_after_sec {
            policy.core.freeze_after = config.freeze_after_sec.map(Duration::from_secs);
        }
        if is_custom || config.hibernate_after_sec != default_cfg.hibernate_after_sec {
            policy.core.hibernate_after = config.hibernate_after_sec.map(Duration::from_secs);
            policy.core.auto_hibernate_enabled = config.hibernate_after_sec.is_some();
        }
        if is_custom || config.max_live_tabs != default_cfg.max_live_tabs {
            policy.max_active_renderers = config.max_live_tabs.max(1);
        }

        // Apply explicit overrides last so caller-supplied values always win.
        if let Some(budget) = overrides.budget_mb {
            policy.budget_mb = budget.max(256);
        }
        if let Some(max_rend) = overrides.max_active_renderers {
            policy.max_active_renderers = max_rend.max(1);
        }
        if let Some(freeze_opt) = overrides.freeze_after_secs {
            policy.core.freeze_after = freeze_opt.map(Duration::from_secs);
        }
        if let Some(hib_opt) = overrides.hibernate_after_secs {
            policy.core.hibernate_after = hib_opt.map(Duration::from_secs);
            if overrides.auto_hibernate_enabled.is_none() {
                policy.core.auto_hibernate_enabled = hib_opt.is_some();
            }
        }
        if let Some(auto_hib) = overrides.auto_hibernate_enabled {
            policy.core.auto_hibernate_enabled = auto_hib;
        }
        if let Some(allow_press_hib) = overrides.allow_pressure_hibernation {
            policy.allow_pressure_hibernation = allow_press_hib;
        }
        if let Some(cap) = overrides.max_freezes_per_tick {
            policy.max_freezes_per_tick = cap.max(1);
        }
        if let Some(cap) = overrides.max_hibernations_per_tick {
            policy.max_hibernations_per_tick = cap.max(1);
        }
        if let Some(grace) = overrides.interaction_grace_secs {
            policy.interaction_grace_period = Duration::from_secs(grace);
        }
        if let Some(protect_local) = overrides.protect_localhost {
            policy.protect_localhost_dev_origins = protect_local;
        }

        // Keep composed `omasium_core::MemoryPolicy` strictly synchronized.
        policy.core.max_live_tabs = policy.max_active_renderers;
        policy.core.protect_pinned_from_hibernate = matches!(
            policy.protect_pinned,
            ProtectPinnedMode::FreezeOnly | ProtectPinnedMode::KeepAwake
        );
        policy
    }

    /// Map a complete [`OmasiumConfig`] (including per-site `sites.*.memory` rules)
    /// into a concrete [`RamPolicy`].
    #[must_use]
    pub fn from_omasium_config(
        config: &OmasiumConfig,
        preset: MemoryPreset,
        machine_ram_mib: u64,
        overrides: &RamPolicyOverrides,
    ) -> Self {
        let mut policy = Self::from_config(&config.memory, preset, machine_ram_mib, overrides);
        for (pattern, rule) in &config.sites {
            if let Some(site_policy) = rule.memory {
                policy
                    .site_policies
                    .insert(pattern.to_ascii_lowercase(), site_policy);
            }
        }
        policy
    }

    /// Extract the composed [`omasium_core::MemoryPolicy`] for `BrowserState::set_memory_policy`.
    #[must_use]
    pub fn to_core_policy(&self) -> MemoryPolicy {
        self.core.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::MockMemorySource;

    #[test]
    fn brief_psi_spike_does_not_flap_and_step_down_requires_hysteresis_and_dwell() {
        let mut sm = PressureStateMachine::default();

        // Normal baseline at t=0s.
        let mut s0 = MockMemorySource::sample_asahi_16gib(0.40, 0.0, 0.0);
        s0.sampled_at_monotonic = Duration::from_secs(0);
        let ev0 = sm.evaluate(&s0, &s0.effective_headroom());
        assert_eq!(ev0.current_level, PressureLevel::Normal);

        // Single brief PSI High spike at t=2s -> must NOT escalate (requires 2 consecutive samples).
        let mut s1 = MockMemorySource::sample_asahi_16gib(0.30, 18.0, 4.0);
        s1.sampled_at_monotonic = Duration::from_secs(2);
        let ev1 = sm.evaluate(&s1, &s1.effective_headroom());
        assert_eq!(ev1.raw_sample_level, PressureLevel::High);
        assert_eq!(ev1.current_level, PressureLevel::Normal);

        // Immediately returns to normal at t=4s -> pending counter resets, still Normal.
        let mut s2 = MockMemorySource::sample_asahi_16gib(0.35, 1.0, 0.0);
        s2.sampled_at_monotonic = Duration::from_secs(4);
        let ev2 = sm.evaluate(&s2, &s2.effective_headroom());
        assert_eq!(ev2.current_level, PressureLevel::Normal);

        // Sustained High PSI over 2 consecutive samples (t=6s, t=8s) -> escalates to High.
        let mut s3 = MockMemorySource::sample_asahi_16gib(0.25, 18.0, 4.0);
        s3.sampled_at_monotonic = Duration::from_secs(6);
        assert_eq!(
            sm.evaluate(&s3, &s3.effective_headroom()).current_level,
            PressureLevel::Normal
        );
        let mut s4 = MockMemorySource::sample_asahi_16gib(0.25, 19.0, 4.5);
        s4.sampled_at_monotonic = Duration::from_secs(8);
        let ev4 = sm.evaluate(&s4, &s4.effective_headroom());
        assert_eq!(ev4.current_level, PressureLevel::High);

        // Inside hysteresis band (some=10% is below enter 15%, but above exit 8%) -> holds High.
        let mut s5 = MockMemorySource::sample_asahi_16gib(0.25, 10.0, 1.0);
        s5.sampled_at_monotonic = Duration::from_secs(50);
        assert_eq!(
            sm.evaluate(&s5, &s5.effective_headroom()).current_level,
            PressureLevel::High
        );

        // Drops cleanly below exit thresholds at t=52s -> dwell timer starts, still High at t=81s.
        let mut s6 = MockMemorySource::sample_asahi_16gib(0.35, 1.0, 0.0);
        s6.sampled_at_monotonic = Duration::from_secs(52);
        assert_eq!(
            sm.evaluate(&s6, &s6.effective_headroom()).current_level,
            PressureLevel::High
        );
        let mut s7 = MockMemorySource::sample_asahi_16gib(0.35, 1.0, 0.0);
        s7.sampled_at_monotonic = Duration::from_secs(81);
        assert_eq!(
            sm.evaluate(&s7, &s7.effective_headroom()).current_level,
            PressureLevel::High
        );

        // At t=82s (30s below exit): steps down strictly ONE tier High -> Elevated.
        let mut s8 = MockMemorySource::sample_asahi_16gib(0.35, 1.0, 0.0);
        s8.sampled_at_monotonic = Duration::from_secs(82);
        assert_eq!(
            sm.evaluate(&s8, &s8.effective_headroom()).current_level,
            PressureLevel::Elevated
        );

        // Another 30s dwell cleanly below Elevated exit (t=84s -> t=114s): steps down Elevated -> Normal.
        let mut s9 = MockMemorySource::sample_asahi_16gib(0.35, 1.0, 0.0);
        s9.sampled_at_monotonic = Duration::from_secs(84);
        assert_eq!(
            sm.evaluate(&s9, &s9.effective_headroom()).current_level,
            PressureLevel::Elevated
        );
        let mut s10 = MockMemorySource::sample_asahi_16gib(0.35, 1.0, 0.0);
        s10.sampled_at_monotonic = Duration::from_secs(114);
        assert_eq!(
            sm.evaluate(&s10, &s10.effective_headroom()).current_level,
            PressureLevel::Normal
        );
    }

    #[test]
    fn maps_presets_config_and_explicit_overrides_into_core_memory_policy() {
        let cfg = MemoryConfig {
            protect_pinned: ProtectPinnedMode::KeepAwake,
            ..MemoryConfig::default()
        };
        let overrides = RamPolicyOverrides {
            budget_mb: Some(1100),
            max_active_renderers: Some(12),
            freeze_after_secs: Some(Some(180)),
            hibernate_after_secs: Some(Some(900)),
            ..RamPolicyOverrides::default()
        };
        let policy = RamPolicy::from_config(&cfg, MemoryPreset::Custom, 16 * 1024, &overrides);
        assert_eq!(policy.budget_mb, 1100);
        assert_eq!(policy.max_active_renderers, 12);
        assert_eq!(policy.core.max_live_tabs, 12);
        assert_eq!(policy.core.freeze_after, Some(Duration::from_secs(180)));
        assert_eq!(policy.core.hibernate_after, Some(Duration::from_secs(900)));
        assert!(policy.core.auto_hibernate_enabled);
        assert_eq!(policy.protect_pinned, ProtectPinnedMode::KeepAwake);
        assert!(policy.core.protect_pinned_from_hibernate);
    }
}
