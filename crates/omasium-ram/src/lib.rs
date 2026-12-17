//! Phase 7 RAM Pressure Engine, Linux Telemetry, Cgroup v2 Confinement, and
//! Tab Memory Explainability for Omasium (`BWB-1566`–`BWB-1569`, `BWB-1572`–`BWB-1574`,
//! `BWB-1576`; `docs/memory.md` §1–§8; `docs/phase-3-ram-probes.md` `B1`/`E1`–`E5`).
//!
//! # Core Architecture Invariants
//! - **Composes directly with `omasium-core`, `omasium-engine`, and `omasium-config`:**
//!   Reuses [`omasium_core::TabLifecycleTier`], [`omasium_core::ProtectionReason`],
//!   [`omasium_core::MemoryPolicy`], [`omasium_config::MemoryConfig`], and
//!   [`omasium_engine::Engine`] without duplicating core enums.
//! - **Phase 3 `E4` Mandatory Surface Retirement:** Hidden tabs immediately emit
//!   [`RamDirective::RetireHiddenSurfacePool`] because CEF `WasHidden(true)` alone
//!   releases `0 MiB` whereas retiring owned Vulkan pools frees `-337.67 MiB` DRM on Retina 2×.
//! - **Phase 3 `E1` Freeze-First Lifecycle:** Eligible background tabs freeze via
//!   `Page.setWebLifecycleState("frozen")` (`0` CPU ticks, `12 ms` wake, `100%` draft intact)
//!   before cooperative `CloseBrowser(false)` hibernation.
//! - **Phase 3 `E2` NO-GO Invariant:** Synthetic Chromium CDP
//!   `Memory.simulatePressureNotification` is strictly forbidden (reclaimed `0.00 MiB`
//!   while faulting `+18 MiB` `Pss_File`).
//! - **Phase 3 `E5` Mandatory Cgroup Escape Prevention:** Every `systemd-run --user --scope`
//!   launch command unconditionally strips `DBUS_SESSION_BUS_ADDRESS` inside the scope
//!   (`env -u DBUS_SESSION_BUS_ADDRESS`) so Chromium cannot escape via `StartTransientUnit`.

pub mod confinement;
pub mod engine;
pub mod pressure;
pub mod telemetry;

pub use confinement::{
    AGENTS_SLICE, AgentSliceBudget, CHROMIUM_ESCAPED_SCOPE_PREFIX, CgroupLimitsSpec,
    ConfinedCommandSpec, ConfinementError, ConfinementRole, FORBIDDEN_CHROMIUM_FLAGS, HUMAN_SLICE,
    MIN_CHROMIUM_TASKS_MAX, MIN_HEADLESS_WORKER_MAX_BYTES, MIN_WAYLAND_WORKER_MAX_BYTES,
    ProfileCacheBudget, STRIPPED_DBUS_ENV_VAR, WorkerAdmissionDecision,
    verify_single_cgroup_confinement,
};
pub use engine::{
    ArchitectureTarget, BrowserMemoryStatus, CacheTrimLevel, DisplayScale, FORBIDDEN_CDP_METHODS,
    FootprintEstimate, LadderStage, LastTransitionRecord, NextTransitionEta, RamDirective,
    RamEngine, RamError, RamTickReport, RegressionScenario, ScheduledTransition,
    TabMemoryExplanation, TabProtection, TierCounts, WakeRestoreOutcome, is_localhost_dev_origin,
    validate_cdp_method,
};
pub use pressure::{
    MemoryPreset, PressureEvaluation, PressureLevel, PressureStateMachine, PressureThresholds,
    RamPolicy, RamPolicyOverrides, SYNTHETIC_CDP_PRESSURE_ALLOWED,
};
pub use telemetry::{
    CgroupLimit, CgroupMemoryEvents, CgroupMemorySample, EffectiveHeadroom, GIB, KIB,
    LinuxMemorySource, MIB, MemInfoSample, MockMemorySource, PsiDelta, PsiMemorySample, PsiMetric,
    SystemMemorySample, SystemMemorySource, ZramDeviceSample, bytes_to_mib, parse_cgroup_limit,
    parse_cgroup_memory_events, parse_cgroup_v2_path, parse_meminfo, parse_psi_memory,
    parse_zram_comp_algorithm, parse_zram_mm_stat, read_cgroup_memory_dir,
    read_zram_devices_from_root, runtime_page_size_bytes,
};

// Re-export composed core & config enums directly (no duplication).
pub use omasium_config::{MemoryConfig, ProtectPinnedMode, SiteMemoryPolicy};
pub use omasium_core::{MemoryPolicy, ProtectionReason, TabLifecycleTier};
