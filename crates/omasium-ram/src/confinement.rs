//! Per-profile cache/storage budgets (`docs/memory.md` §3.3–§3.4, `E9`/`E11`,
//! `BWB-1574`) and validated Linux `systemd-run --user --scope` cgroup v2
//! confinement builder (`docs/memory.md` §4.1 & §5.1; `docs/phase-3-ram-probes.md` §8 `E5`).
//!
//! # Phase 3 `E5` Mandatory Escape Prevention
//! On systemd desktop sessions, Chromium / CEF 158 silently calls
//! `org.freedesktop.systemd1.Manager.StartTransientUnit` over
//! `DBUS_SESSION_BUS_ADDRESS` and moves the browser process PID into
//! `app-org.chromium.Chromium-<pid>.scope`, escaping our cgroup limits.
//! Every [`ConfinedCommandSpec`] therefore unconditionally wraps the target
//! executable with `env -u DBUS_SESSION_BUS_ADDRESS` and verifies this invariant
//! in [`ConfinedCommandSpec::validate`].

use crate::pressure::{MemoryPreset, PressureLevel};
use crate::telemetry::MIB;
use serde::{Deserialize, Serialize};
use std::process::Command;
use thiserror::Error;

/// Systemd slice for the shared human browser host (`omasium-cef` + descendants).
pub const HUMAN_SLICE: &str = "app-omasium-human.slice";
/// Systemd slice enforcing aggregate budgets across all confined external agent workers.
pub const AGENTS_SLICE: &str = "app-omasium-agents.slice";
/// Environment variable that MUST be stripped inside every confined scope (`E5`).
pub const STRIPPED_DBUS_ENV_VAR: &str = "DBUS_SESSION_BUS_ADDRESS";
/// Chromium scope prefix created when Chromium escapes confinement over D-Bus (`E5`).
pub const CHROMIUM_ESCAPED_SCOPE_PREFIX: &str = "app-org.chromium.Chromium-";

/// Minimum safe `MemoryMax` floor for a headless software external worker (`E5`: 157 MiB peak).
pub const MIN_HEADLESS_WORKER_MAX_BYTES: u64 = 256 * MIB;
/// Minimum safe `MemoryMax` floor for a Wayland GPU external worker (`E5`: 360 MiB cold peak).
pub const MIN_WAYLAND_WORKER_MAX_BYTES: u64 = 384 * MIB;
/// Minimum safe `TasksMax` for a sandboxed multi-process Chromium tree.
pub const MIN_CHROMIUM_TASKS_MAX: u32 = 64;

/// Chromium CLI switches explicitly forbidden by `docs/memory.md` §8.3.
pub const FORBIDDEN_CHROMIUM_FLAGS: &[&str] = &[
    "--no-sandbox",
    "--single-process",
    "--in-process-gpu",
    "--disable-site-isolation-trials",
];

/// Validation errors emitted when constructing or verifying cgroup confinement specs.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ConfinementError {
    #[error("confined launcher program must be 'systemd-run', got '{0}'")]
    InvalidLauncherProgram(String),
    #[error("confined command must invoke systemd-run with '--user' and '--scope'")]
    MissingSystemdScopeFlags,
    #[error("invalid systemd slice name '{0}'")]
    InvalidSliceName(String),
    #[error("invalid systemd scope unit name '{0}'")]
    InvalidUnitName(String),
    #[error("target executable program cannot be empty")]
    EmptyTargetProgram,
    #[error(
        "E5 escape prevention violated: command must strip {STRIPPED_DBUS_ENV_VAR} via `env -u {STRIPPED_DBUS_ENV_VAR}`"
    )]
    MissingDbusStrip,
    #[error("MemoryAccounting=yes is required on all confined scopes")]
    MissingMemoryAccounting,
    #[error(
        "external agent slice '{AGENTS_SLICE}' requires an explicit bounded MemoryMax and MemoryHigh"
    )]
    UnboundedAgentMemoryLimit,
    #[error("MemoryHigh ({high_bytes} B) must not exceed MemoryMax ({max_bytes} B)")]
    InvalidMemoryBounds { high_bytes: u64, max_bytes: u64 },
    #[error("MemoryMax ({max_bytes} B) is below minimum safe Chromium floor ({floor_bytes} B)")]
    MemoryMaxBelowFloor { max_bytes: u64, floor_bytes: u64 },
    #[error("TasksMax ({0}) is below minimum safe Chromium floor ({MIN_CHROMIUM_TASKS_MAX})")]
    TasksMaxTooLow(u32),
    #[error("CPUWeight ({0}) must be within systemd range 1..=10000")]
    InvalidCpuWeight(u32),
    #[error("forbidden Chromium anti-pattern flag '{0}' rejected (docs/memory.md §8.3)")]
    ForbiddenChromiumFlag(String),
    #[error(
        "cgroup v2 escape detected (expected single cgroup containing '{expected_unit}', observed {distinct_cgroups:?})"
    )]
    CgroupEscapeDetected {
        expected_unit: String,
        distinct_cgroups: Vec<String>,
    },
}

// ---------------------------------------------------------------------------
// Per-Profile Cache, Storage & BFCache Budgets (E9 / E11, BWB-1574)
// ---------------------------------------------------------------------------

/// Per-profile cache, storage, thumbnail LRU, and BFCache caps scaled to
/// machine RAM and preset (`docs/memory.md` §3.3–§3.4, `E9`/`E11`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCacheBudget {
    pub preset: MemoryPreset,
    pub is_private: bool,
    /// Per-profile HTTP / media disk cache cap in bytes (`0` for private sessions).
    pub http_disk_cache_bytes: u64,
    /// Per-profile Mesa / Chromium GPU shader cache cap in bytes.
    pub gpu_shader_cache_bytes: u64,
    /// Per-profile V8 JS/Wasm code cache cap in bytes (`0` for private sessions).
    pub code_cache_bytes: u64,
    /// Chromium `BackForwardCacheSize:cache_size` limit (`E11`).
    pub bfcache_max_entries: usize,
    /// Chromium `BackForwardCacheSize:foreground_cache_size` limit (`E11`).
    pub bfcache_foreground_entries: usize,
    /// Chromium `BackForwardCacheTimeToLiveControl:time_to_live_seconds` (`E11`).
    pub bfcache_ttl_secs: u64,
    /// Shell encoded thumbnail LRU cap in bytes (`16 MiB` balanced trial; `0` for private).
    pub thumbnail_lru_bytes: u64,
    /// Decoded 32x32 RGBA favicon LRU cap (`256` balanced trial -> 1 MiB pixel data).
    pub favicon_cache_entries: usize,
    /// Ephemeral scratch quota for private sessions / tmpfs safety (`docs/memory.md` §3.4).
    pub private_scratch_quota_bytes: u64,
    /// Advisory SQLite page cache budget per connection in KiB.
    pub sqlite_page_cache_kib: u64,
}

impl ProfileCacheBudget {
    /// Compute per-profile cache and BFCache budgets scaled to machine physical RAM
    /// (in MiB) and the active [`MemoryPreset`].
    #[must_use]
    pub fn for_machine_and_preset(
        machine_ram_mib: u64,
        preset: MemoryPreset,
        is_private: bool,
    ) -> Self {
        // Scale cache footprints gently across 8 GiB, 16 GiB, and 32 GiB+ hosts.
        let (scale_num, scale_den): (u64, u64) = if machine_ram_mib <= 10 * 1024 {
            (3, 4) // 0.75x on constrained 8 GiB hosts
        } else if machine_ram_mib <= 24 * 1024 {
            (1, 1) // 1.00x on 16 GiB Asahi / desktop laptops
        } else {
            (3, 2) // 1.50x on 32 GiB+ workstations
        };
        let scale = |base_mib: u64| -> u64 {
            base_mib
                .saturating_mul(scale_num)
                .saturating_div(scale_den)
                .max(16)
                .saturating_mul(MIB)
        };

        let mut budget = match preset {
            MemoryPreset::Light => Self {
                preset,
                is_private,
                http_disk_cache_bytes: scale(128),
                gpu_shader_cache_bytes: scale(48),
                code_cache_bytes: scale(48),
                bfcache_max_entries: 1,
                bfcache_foreground_entries: 1,
                bfcache_ttl_secs: 60,
                thumbnail_lru_bytes: 8 * MIB,
                favicon_cache_entries: 128,
                private_scratch_quota_bytes: scale(128),
                sqlite_page_cache_kib: 4096,
            },
            MemoryPreset::Balanced | MemoryPreset::Custom => Self {
                preset,
                is_private,
                http_disk_cache_bytes: scale(256),
                gpu_shader_cache_bytes: scale(96),
                code_cache_bytes: scale(96),
                // Exact trial values from docs/memory.md §3.3 & §3.4:
                bfcache_max_entries: 2,
                bfcache_foreground_entries: 1,
                bfcache_ttl_secs: 90,
                thumbnail_lru_bytes: 16 * MIB,
                favicon_cache_entries: 256,
                private_scratch_quota_bytes: scale(256),
                sqlite_page_cache_kib: 8192,
            },
            MemoryPreset::Performance => Self {
                preset,
                is_private,
                http_disk_cache_bytes: scale(512),
                gpu_shader_cache_bytes: scale(192),
                code_cache_bytes: scale(192),
                bfcache_max_entries: if machine_ram_mib > 24 * 1024 { 6 } else { 4 },
                bfcache_foreground_entries: 1,
                bfcache_ttl_secs: 300,
                thumbnail_lru_bytes: 24 * MIB,
                favicon_cache_entries: 512,
                private_scratch_quota_bytes: scale(512),
                sqlite_page_cache_kib: 16_384,
            },
        };

        if is_private {
            // Private sessions MUST NEVER write persistent HTTP/code caches or capture thumbnails.
            budget.http_disk_cache_bytes = 0;
            budget.code_cache_bytes = 0;
            budget.thumbnail_lru_bytes = 0;
        }
        budget
    }

    /// Proportionally tighten per-profile disk/shader/code caches when multiple
    /// persistent human profiles are open concurrently so aggregate usage stays bounded.
    #[must_use]
    pub fn scaled_for_active_profiles(&self, active_profiles: usize) -> Self {
        let count = active_profiles.max(1) as u64;
        if count == 1 || self.is_private {
            return self.clone();
        }
        // Divide softly (total aggregate grows sub-linearly) while keeping safe minimum floors.
        let divisor = count.min(4);
        let adjust = |bytes: u64, floor_mib: u64| -> u64 {
            if bytes == 0 {
                0
            } else {
                (bytes.saturating_mul(2) / (divisor + 1)).max(floor_mib * MIB)
            }
        };
        Self {
            http_disk_cache_bytes: adjust(self.http_disk_cache_bytes, 32),
            gpu_shader_cache_bytes: adjust(self.gpu_shader_cache_bytes, 16),
            code_cache_bytes: adjust(self.code_cache_bytes, 16),
            ..self.clone()
        }
    }

    /// Total persistent disk/shader/code cache footprint cap in bytes.
    #[must_use]
    pub const fn total_persistent_cache_bytes(&self) -> u64 {
        self.http_disk_cache_bytes
            .saturating_add(self.gpu_shader_cache_bytes)
            .saturating_add(self.code_cache_bytes)
    }

    /// Render validated Chromium/CEF feature and cache switches for this budget
    /// (`docs/memory.md` §3.3 `E11`). Never emits sandbox-weakening flags.
    #[must_use]
    pub fn chromium_args(&self) -> Vec<String> {
        let disk_cache_arg = if self.is_private {
            "--disk-cache-size=1".to_owned()
        } else {
            format!("--disk-cache-size={}", self.http_disk_cache_bytes)
        };
        let bfcache_feature = format!(
            "--enable-features=BackForwardCacheSize:cache_size/{}/foreground_cache_size/{},BackForwardCacheTimeToLiveControl:time_to_live_seconds/{}",
            self.bfcache_max_entries, self.bfcache_foreground_entries, self.bfcache_ttl_secs
        );
        let shader_kib = (self.gpu_shader_cache_bytes / 1024).max(1024);
        vec![
            disk_cache_arg,
            format!("--gpu-program-cache-size-kb={shader_kib}"),
            bfcache_feature,
        ]
    }
}

// ---------------------------------------------------------------------------
// Cgroup v2 Confinement & systemd-run --user --scope Builder (E5)
// ---------------------------------------------------------------------------

/// High-level confinement role determining slice placement, limits, and OOM policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfinementRole {
    /// Shared human browser host under `app-omasium-human.slice`.
    HumanHost { session_id: String },
    /// Isolated disposable external agent worker under `app-omasium-agents.slice`.
    AgentWorker {
        worker_id: String,
        headless_software: bool,
    },
}

/// Resource limits and systemd unit properties for a confined scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupLimitsSpec {
    pub slice: String,
    pub unit_name: String,
    pub memory_accounting: bool,
    pub memory_high_bytes: Option<u64>,
    pub memory_max_bytes: Option<u64>,
    pub memory_swap_max_bytes: Option<u64>,
    pub tasks_max: u32,
    pub cpu_weight: u32,
    /// When `true`, sets `OOMPolicy=kill` (cgroup `memory.oom.group=1`) so an
    /// OOM inside a disposable worker cleanly reaps the entire worker tree (§4.1).
    pub oom_group: bool,
    /// Minimum required safe `MemoryMax` floor validated by [`ConfinedCommandSpec::validate`].
    pub min_memory_floor_bytes: u64,
}

impl CgroupLimitsSpec {
    /// Build validated cgroup v2 limits for the shared human browser host under
    /// `app-omasium-human.slice`, scaled to machine physical RAM (MiB) and preset.
    #[must_use]
    pub fn for_human_host(session_id: &str, machine_ram_mib: u64, preset: MemoryPreset) -> Self {
        let ram_bytes = machine_ram_mib.max(4096).saturating_mul(MIB);
        let (high_pct, max_pct): (u64, u64) = match preset {
            MemoryPreset::Light => (45, 60),
            MemoryPreset::Balanced | MemoryPreset::Custom => (55, 70),
            MemoryPreset::Performance => (65, 80),
        };
        let high = (ram_bytes / 100).saturating_mul(high_pct).max(1536 * MIB);
        let max = (ram_bytes / 100)
            .saturating_mul(max_pct)
            .max(high.saturating_add(512 * MIB));
        let sanitized = sanitize_unit_component(session_id, "main");
        Self {
            slice: HUMAN_SLICE.to_owned(),
            unit_name: format!("omasium-human-{sanitized}.scope"),
            memory_accounting: true,
            memory_high_bytes: Some(high),
            memory_max_bytes: Some(max),
            memory_swap_max_bytes: None,
            tasks_max: 2048,
            cpu_weight: 150,
            oom_group: false,
            min_memory_floor_bytes: MIN_WAYLAND_WORKER_MAX_BYTES,
        }
    }

    /// Build validated cgroup v2 limits for an isolated external agent worker under
    /// `app-omasium-agents.slice`, informed by Phase 3 `E5` empirical peaks.
    #[must_use]
    pub fn for_agent_worker(
        worker_id: &str,
        headless_software: bool,
        machine_ram_mib: u64,
        preset: MemoryPreset,
    ) -> Self {
        let (high_mib, max_mib, swap_max_mib): (u64, u64, u64) =
            match (preset, headless_software, machine_ram_mib <= 10 * 1024) {
                // Constrained 8 GiB or Light preset:
                (MemoryPreset::Light, true, _) | (_, true, true) => (384, 512, 256),
                (MemoryPreset::Light, false, _) | (_, false, true) => (512, 640, 256),
                // Balanced 16 GiB Asahi / desktop:
                (MemoryPreset::Balanced | MemoryPreset::Custom, true, false) => (512, 768, 384),
                (MemoryPreset::Balanced | MemoryPreset::Custom, false, false) => (640, 896, 384),
                // Performance 32 GiB+ workstation:
                (MemoryPreset::Performance, true, false) => (768, 1024, 512),
                (MemoryPreset::Performance, false, false) => (896, 1280, 512),
            };
        let sanitized = sanitize_unit_component(worker_id, "worker");
        Self {
            slice: AGENTS_SLICE.to_owned(),
            unit_name: format!("omasium-agent-{sanitized}.scope"),
            memory_accounting: true,
            memory_high_bytes: Some(high_mib * MIB),
            memory_max_bytes: Some(max_mib * MIB),
            memory_swap_max_bytes: Some(swap_max_mib * MIB),
            tasks_max: 512,
            cpu_weight: 50,
            oom_group: true,
            min_memory_floor_bytes: if headless_software {
                MIN_HEADLESS_WORKER_MAX_BYTES
            } else {
                MIN_WAYLAND_WORKER_MAX_BYTES
            },
        }
    }
}

/// Validated `systemd-run --user --scope` launch command specification with
/// mandatory `env -u DBUS_SESSION_BUS_ADDRESS` confinement (`E5`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfinedCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub slice: String,
    pub unit_name: String,
    pub limits: CgroupLimitsSpec,
    pub unset_env_vars: Vec<String>,
    pub target_program: String,
    pub target_args: Vec<String>,
}

impl ConfinedCommandSpec {
    /// Build and validate a `systemd-run --user --scope` command specification.
    pub fn build(
        limits: CgroupLimitsSpec,
        target_program: impl Into<String>,
        target_args: Vec<String>,
    ) -> Result<Self, ConfinementError> {
        let target_program = target_program.into();
        let mut args = vec![
            "--user".to_owned(),
            "--scope".to_owned(),
            "--quiet".to_owned(),
            format!("--unit={}", limits.unit_name),
            format!("--slice={}", limits.slice),
        ];

        if limits.memory_accounting {
            args.push("-p".to_owned());
            args.push("MemoryAccounting=yes".to_owned());
        }
        if let Some(high) = limits.memory_high_bytes {
            args.push("-p".to_owned());
            args.push(format!("MemoryHigh={high}"));
        }
        if let Some(max) = limits.memory_max_bytes {
            args.push("-p".to_owned());
            args.push(format!("MemoryMax={max}"));
        }
        if let Some(swap_max) = limits.memory_swap_max_bytes {
            args.push("-p".to_owned());
            args.push(format!("MemorySwapMax={swap_max}"));
        }
        args.push("-p".to_owned());
        args.push(format!("TasksMax={}", limits.tasks_max));
        args.push("-p".to_owned());
        args.push(format!("CPUWeight={}", limits.cpu_weight));
        if limits.oom_group {
            args.push("-p".to_owned());
            args.push("OOMPolicy=kill".to_owned());
        }

        // Phase 3 E5 mandatory escape prevention: strip DBUS_SESSION_BUS_ADDRESS
        // inside the transient scope before exec'ing Chromium/CEF.
        args.push("--".to_owned());
        args.push("env".to_owned());
        args.push("-u".to_owned());
        args.push(STRIPPED_DBUS_ENV_VAR.to_owned());
        args.push(target_program.clone());
        args.extend(target_args.iter().cloned());

        let spec = Self {
            program: "systemd-run".to_owned(),
            args,
            slice: limits.slice.clone(),
            unit_name: limits.unit_name.clone(),
            limits,
            unset_env_vars: vec![STRIPPED_DBUS_ENV_VAR.to_owned()],
            target_program,
            target_args,
        };
        spec.validate()?;
        Ok(spec)
    }

    /// Build a validated confined command from a [`ConfinementRole`], machine RAM, and preset.
    pub fn for_role(
        role: &ConfinementRole,
        machine_ram_mib: u64,
        preset: MemoryPreset,
        target_program: impl Into<String>,
        target_args: Vec<String>,
    ) -> Result<Self, ConfinementError> {
        let limits = match role {
            ConfinementRole::HumanHost { session_id } => {
                CgroupLimitsSpec::for_human_host(session_id, machine_ram_mib, preset)
            }
            ConfinementRole::AgentWorker {
                worker_id,
                headless_software,
            } => CgroupLimitsSpec::for_agent_worker(
                worker_id,
                *headless_software,
                machine_ram_mib,
                preset,
            ),
        };
        Self::build(limits, target_program, target_args)
    }

    /// Return the full argv (`[program, ...args]`) suitable for logging or verification.
    #[must_use]
    pub fn argv(&self) -> Vec<String> {
        let mut full = Vec::with_capacity(1 + self.args.len());
        full.push(self.program.clone());
        full.extend(self.args.iter().cloned());
        full
    }

    /// Materialize a ready-to-spawn [`std::process::Command`].
    ///
    /// Note: Keep `DBUS_SESSION_BUS_ADDRESS` intact on the outer `systemd-run`
    /// client so it can talk to `systemd --user`, while stripping it inside the
    /// scope via `env -u DBUS_SESSION_BUS_ADDRESS` before exec'ing Chromium (`E5`).
    #[must_use]
    pub fn to_std_command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args);
        cmd
    }

    /// Exhaustively validate every confinement, bounds, and security invariant.
    pub fn validate(&self) -> Result<(), ConfinementError> {
        if self.program != "systemd-run" {
            return Err(ConfinementError::InvalidLauncherProgram(
                self.program.clone(),
            ));
        }
        if !self.args.iter().any(|a| a == "--user") || !self.args.iter().any(|a| a == "--scope") {
            return Err(ConfinementError::MissingSystemdScopeFlags);
        }
        if !is_valid_systemd_name(&self.slice, ".slice") {
            return Err(ConfinementError::InvalidSliceName(self.slice.clone()));
        }
        if !is_valid_systemd_name(&self.unit_name, ".scope") {
            return Err(ConfinementError::InvalidUnitName(self.unit_name.clone()));
        }
        if self.target_program.trim().is_empty() {
            return Err(ConfinementError::EmptyTargetProgram);
        }
        if !self.limits.memory_accounting || !self.args.iter().any(|a| a == "MemoryAccounting=yes")
        {
            return Err(ConfinementError::MissingMemoryAccounting);
        }
        if self.limits.tasks_max < MIN_CHROMIUM_TASKS_MAX {
            return Err(ConfinementError::TasksMaxTooLow(self.limits.tasks_max));
        }
        if !(1..=10_000).contains(&self.limits.cpu_weight) {
            return Err(ConfinementError::InvalidCpuWeight(self.limits.cpu_weight));
        }

        // Enforce bounded memory on external agents slice.
        if self.slice == AGENTS_SLICE
            && (self.limits.memory_max_bytes.is_none() || self.limits.memory_high_bytes.is_none())
        {
            return Err(ConfinementError::UnboundedAgentMemoryLimit);
        }
        if let (Some(high), Some(max)) =
            (self.limits.memory_high_bytes, self.limits.memory_max_bytes)
            && high > max
        {
            return Err(ConfinementError::InvalidMemoryBounds {
                high_bytes: high,
                max_bytes: max,
            });
        }
        if let Some(max) = self.limits.memory_max_bytes
            && max < self.limits.min_memory_floor_bytes
        {
            return Err(ConfinementError::MemoryMaxBelowFloor {
                max_bytes: max,
                floor_bytes: self.limits.min_memory_floor_bytes,
            });
        }

        // Phase 3 E5 invariant: `env -u DBUS_SESSION_BUS_ADDRESS` MUST appear before target_program.
        let has_env_strip_in_args = self
            .args
            .windows(3)
            .any(|w| w[0] == "env" && w[1] == "-u" && w[2] == STRIPPED_DBUS_ENV_VAR);
        let has_unset_record = self
            .unset_env_vars
            .iter()
            .any(|v| v == STRIPPED_DBUS_ENV_VAR);
        if !has_env_strip_in_args || !has_unset_record {
            return Err(ConfinementError::MissingDbusStrip);
        }

        // Reject sandbox-weakening Chromium anti-patterns (docs/memory.md §8.3).
        for arg in &self.target_args {
            for &forbidden in FORBIDDEN_CHROMIUM_FLAGS {
                if arg == forbidden || arg.starts_with(&format!("{forbidden}=")) {
                    return Err(ConfinementError::ForbiddenChromiumFlag(arg.clone()));
                }
            }
        }

        Ok(())
    }
}

/// Verify post-launch that 100% of descendant processes stayed confined inside
/// `expected_unit` without escaping into `app-org.chromium.Chromium-*.scope` (`E5`).
pub fn verify_single_cgroup_confinement(
    distinct_cgroups: &[String],
    expected_unit: &str,
) -> Result<(), ConfinementError> {
    if distinct_cgroups.len() != 1 {
        return Err(ConfinementError::CgroupEscapeDetected {
            expected_unit: expected_unit.to_owned(),
            distinct_cgroups: distinct_cgroups.to_vec(),
        });
    }
    let only = &distinct_cgroups[0];
    if only.contains(CHROMIUM_ESCAPED_SCOPE_PREFIX) || !only.contains(expected_unit) {
        return Err(ConfinementError::CgroupEscapeDetected {
            expected_unit: expected_unit.to_owned(),
            distinct_cgroups: distinct_cgroups.to_vec(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Aggregate Agent Slice Budget & Worker Admission Control (§4.1 & §5.1)
// ---------------------------------------------------------------------------

/// Aggregate resource budget for `app-omasium-agents.slice`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSliceBudget {
    pub slice: String,
    pub memory_high_bytes: u64,
    pub memory_max_bytes: u64,
    pub max_concurrent_workers: usize,
    /// Safety margin reserved before admitting an additional worker.
    pub admission_safety_margin_bytes: u64,
}

/// Result of evaluating whether a new external agent worker may start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkerAdmissionDecision {
    Admit,
    Defer { reason: String },
}

impl AgentSliceBudget {
    /// Compute aggregate `app-omasium-agents.slice` limits scaled to machine RAM and preset.
    #[must_use]
    pub fn for_machine_and_preset(machine_ram_mib: u64, preset: MemoryPreset) -> Self {
        let (high_mib, max_mib, max_workers): (u64, u64, usize) =
            if machine_ram_mib <= 10 * 1024 || preset == MemoryPreset::Light {
                (768, 1024, 2)
            } else if machine_ram_mib <= 24 * 1024 || preset != MemoryPreset::Performance {
                (1536, 2048, 3)
            } else {
                (3072, 4096, 6)
            };
        Self {
            slice: AGENTS_SLICE.to_owned(),
            memory_high_bytes: high_mib * MIB,
            memory_max_bytes: max_mib * MIB,
            max_concurrent_workers: max_workers,
            admission_safety_margin_bytes: 128 * MIB,
        }
    }

    /// Evaluate worker admission per `docs/memory.md` §4.1 & §4.2.
    #[must_use]
    pub fn check_admission(
        &self,
        pressure: PressureLevel,
        active_workers: usize,
        aggregate_current_bytes: u64,
        proposed_worker_peak_bytes: u64,
    ) -> WorkerAdmissionDecision {
        if pressure >= PressureLevel::High {
            return WorkerAdmissionDecision::Defer {
                reason: format!("new external workers deferred under {pressure} pressure"),
            };
        }
        if active_workers >= self.max_concurrent_workers {
            return WorkerAdmissionDecision::Defer {
                reason: format!(
                    "worker concurrency cap reached ({active_workers}/{})",
                    self.max_concurrent_workers
                ),
            };
        }
        let projected = aggregate_current_bytes
            .saturating_add(proposed_worker_peak_bytes)
            .saturating_add(self.admission_safety_margin_bytes);
        if projected > self.memory_max_bytes {
            return WorkerAdmissionDecision::Defer {
                reason: format!(
                    "projected aggregate agent slice usage ({} MiB) exceeds MemoryMax ({} MiB)",
                    projected / MIB,
                    self.memory_max_bytes / MIB
                ),
            };
        }
        WorkerAdmissionDecision::Admit
    }
}

fn sanitize_unit_component(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn is_valid_systemd_name(name: &str, required_suffix: &str) -> bool {
    if !name.ends_with(required_suffix) || name.len() <= required_suffix.len() {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_validated_human_and_agent_scopes_with_dbus_strip() {
        let human = ConfinedCommandSpec::for_role(
            &ConfinementRole::HumanHost {
                session_id: "desktop-1".to_owned(),
            },
            16 * 1024,
            MemoryPreset::Balanced,
            "/usr/lib/omasium/omasium-cef",
            vec!["--ozone-platform=wayland".to_owned()],
        )
        .expect("human scope valid");
        assert_eq!(human.slice, HUMAN_SLICE);
        assert!(
            human
                .argv()
                .windows(3)
                .any(|w| { w == ["env", "-u", "DBUS_SESSION_BUS_ADDRESS"] })
        );

        let agent = ConfinedCommandSpec::for_role(
            &ConfinementRole::AgentWorker {
                worker_id: "codex/job#42".to_owned(),
                headless_software: true,
            },
            16 * 1024,
            MemoryPreset::Balanced,
            "/usr/lib/omasium/omasium-cef",
            vec![
                "--ozone-platform=headless".to_owned(),
                "--disable-gpu".to_owned(),
            ],
        )
        .expect("agent scope valid");
        assert_eq!(agent.slice, AGENTS_SLICE);
        assert_eq!(agent.unit_name, "omasium-agent-codex-job-42.scope");
        assert!(agent.limits.memory_max_bytes.is_some());
        assert!(agent.limits.oom_group);
        assert!(agent.argv().iter().any(|a| a == "OOMPolicy=kill"));
        assert!(
            agent
                .argv()
                .windows(3)
                .any(|w| { w == ["env", "-u", "DBUS_SESSION_BUS_ADDRESS"] })
        );
    }

    #[test]
    fn rejects_unbounded_agent_scope_missing_dbus_strip_and_sandbox_antipatterns() {
        let mut limits =
            CgroupLimitsSpec::for_agent_worker("a1", true, 16 * 1024, MemoryPreset::Balanced);
        limits.memory_max_bytes = None;
        let err = ConfinedCommandSpec::build(limits, "/bin/omasium-cef", vec![]).unwrap_err();
        assert_eq!(err, ConfinementError::UnboundedAgentMemoryLimit);

        let limits =
            CgroupLimitsSpec::for_agent_worker("a2", true, 16 * 1024, MemoryPreset::Balanced);
        let err =
            ConfinedCommandSpec::build(limits, "/bin/omasium-cef", vec!["--no-sandbox".to_owned()])
                .unwrap_err();
        assert!(matches!(err, ConfinementError::ForbiddenChromiumFlag(_)));

        let mut valid = ConfinedCommandSpec::for_role(
            &ConfinementRole::AgentWorker {
                worker_id: "a3".to_owned(),
                headless_software: true,
            },
            16 * 1024,
            MemoryPreset::Balanced,
            "/bin/omasium-cef",
            vec![],
        )
        .unwrap();
        valid.unset_env_vars.clear();
        assert_eq!(
            valid.validate().unwrap_err(),
            ConfinementError::MissingDbusStrip
        );
    }

    #[test]
    fn detects_phase3_e5_chromium_dbus_cgroup_escape() {
        let ok = verify_single_cgroup_confinement(
            &["/user.slice/app-omasium-agents.slice/omasium-agent-w1.scope".to_owned()],
            "omasium-agent-w1.scope",
        );
        assert!(ok.is_ok());

        let escaped = verify_single_cgroup_confinement(
            &[
                "/user.slice/app.slice/app-org.chromium.Chromium-337244.scope".to_owned(),
                "/user.slice/app-omasium-agents.slice/omasium-agent-w1.scope".to_owned(),
            ],
            "omasium-agent-w1.scope",
        );
        assert!(matches!(
            escaped,
            Err(ConfinementError::CgroupEscapeDetected { .. })
        ));
    }

    #[test]
    fn cache_budgets_scale_by_ram_preset_and_private_isolation() {
        let light =
            ProfileCacheBudget::for_machine_and_preset(8 * 1024, MemoryPreset::Light, false);
        let balanced =
            ProfileCacheBudget::for_machine_and_preset(16 * 1024, MemoryPreset::Balanced, false);
        let perf =
            ProfileCacheBudget::for_machine_and_preset(32 * 1024, MemoryPreset::Performance, false);
        let private =
            ProfileCacheBudget::for_machine_and_preset(16 * 1024, MemoryPreset::Balanced, true);

        assert!(light.total_persistent_cache_bytes() < balanced.total_persistent_cache_bytes());
        assert!(balanced.total_persistent_cache_bytes() < perf.total_persistent_cache_bytes());
        assert_eq!(balanced.bfcache_max_entries, 2);
        assert_eq!(balanced.bfcache_ttl_secs, 90);
        assert_eq!(balanced.thumbnail_lru_bytes, 16 * MIB);
        assert_eq!(private.http_disk_cache_bytes, 0);
        assert_eq!(private.code_cache_bytes, 0);
        assert_eq!(private.thumbnail_lru_bytes, 0);

        let multi = balanced.scaled_for_active_profiles(4);
        assert!(multi.http_disk_cache_bytes < balanced.http_disk_cache_bytes);
    }
}
