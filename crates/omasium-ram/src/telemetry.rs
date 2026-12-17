//! Pure-Rust Linux memory, PSI, zram, and cgroup v2 telemetry sampler
//! (`docs/memory.md` §4 & §7.2; `docs/phase-3-ram-probes.md`).
//!
//! Provides:
//! - Pure-Rust parsers for `/proc/pressure/memory`, `/proc/meminfo`,
//!   `/sys/block/zram*/mm_stat`, and cgroup v2 memory accounting files.
//! - Injectable [`SystemMemorySource`] trait with a real [`LinuxMemorySource`]
//!   and a deterministic [`MockMemorySource`] for headless testing.
//! - Zram-aware, cgroup-aware [`EffectiveHeadroom`] calculation accounting for
//!   `MemAvailable`, zram compression ratio (`orig_data_size / compr_data_size`),
//!   cgroup headroom (`memory.high - memory.current`), and PSI `some`/`full`
//!   stall metrics.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Bytes in one KiB (`1024`).
pub const KIB: u64 = 1024;
/// Bytes in one MiB (`1024 * 1024`).
pub const MIB: u64 = 1024 * 1024;
/// Bytes in one GiB (`1024 * 1024 * 1024`).
pub const GIB: u64 = 1024 * 1024 * 1024;

/// Query the runtime OS page size in bytes (`16384` on Asahi ARM64, `4096` on x86_64).
#[must_use]
pub fn runtime_page_size_bytes() -> u64 {
    #[cfg(unix)]
    {
        // SAFETY: `sysconf(_SC_PAGESIZE)` is thread-safe and has no memory safety preconditions.
        let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if sz > 0 { sz as u64 } else { 4096 }
    }
    #[cfg(not(unix))]
    {
        4096
    }
}

/// Convert bytes to MiB as `f64`.
#[must_use]
pub fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / MIB as f64
}

/// Single Linux PSI line (`some` or `full`) from `/proc/pressure/memory` or
/// cgroup v2 `memory.pressure`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PsiMetric {
    pub avg10: f64,
    pub avg60: f64,
    pub avg300: f64,
    pub total_us: u64,
}

/// Parsed Linux memory PSI sample containing `some` and `full` stall lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PsiMemorySample {
    pub some: Option<PsiMetric>,
    pub full: Option<PsiMetric>,
}

/// Cumulative stall delta between two [`PsiMemorySample`] readings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PsiDelta {
    pub some_delta_us: u64,
    pub full_delta_us: u64,
    /// Percentage of `elapsed` wall/monotonic time stalled in `some` (`0.0..=100.0`).
    pub some_pct: f64,
    /// Percentage of `elapsed` wall/monotonic time stalled in `full` (`0.0..=100.0`).
    pub full_pct: f64,
}

impl PsiMemorySample {
    /// Construct a [`PsiMemorySample`] with explicit `avg10` and `total_us` values.
    #[must_use]
    pub const fn new(
        some_avg10: f64,
        some_total_us: u64,
        full_avg10: f64,
        full_total_us: u64,
    ) -> Self {
        Self {
            some: Some(PsiMetric {
                avg10: some_avg10,
                avg60: some_avg10,
                avg300: some_avg10,
                total_us: some_total_us,
            }),
            full: Some(PsiMetric {
                avg10: full_avg10,
                avg60: full_avg10,
                avg300: full_avg10,
                total_us: full_total_us,
            }),
        }
    }

    #[must_use]
    pub fn some_avg10(&self) -> f64 {
        self.some.map_or(0.0, |m| m.avg10)
    }

    #[must_use]
    pub fn full_avg10(&self) -> f64 {
        self.full.map_or(0.0, |m| m.avg10)
    }

    /// Compute monotonic stall-time deltas and window percentages against `prev`.
    #[must_use]
    pub fn delta_since(&self, prev: &Self, elapsed: Duration) -> PsiDelta {
        let some_delta_us = match (prev.some, self.some) {
            (Some(b), Some(a)) => a.total_us.saturating_sub(b.total_us),
            _ => 0,
        };
        let full_delta_us = match (prev.full, self.full) {
            (Some(b), Some(a)) => a.total_us.saturating_sub(b.total_us),
            _ => 0,
        };
        let elapsed_us = elapsed.as_micros();
        if elapsed_us == 0 {
            return PsiDelta {
                some_delta_us,
                full_delta_us,
                some_pct: 0.0,
                full_pct: 0.0,
            };
        }
        let denom = elapsed_us as f64;
        PsiDelta {
            some_delta_us,
            full_delta_us,
            some_pct: ((some_delta_us as f64 / denom) * 100.0).clamp(0.0, 100.0),
            full_pct: ((full_delta_us as f64 / denom) * 100.0).clamp(0.0, 100.0),
        }
    }
}

/// Host memory summary parsed from `/proc/meminfo` (fields in KiB).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemInfoSample {
    pub mem_total_kib: u64,
    pub mem_free_kib: u64,
    pub mem_available_kib: u64,
    pub buffers_kib: u64,
    pub cached_kib: u64,
    pub shmem_kib: u64,
    pub swap_total_kib: u64,
    pub swap_free_kib: u64,
}

impl MemInfoSample {
    #[must_use]
    pub const fn mem_total_bytes(&self) -> u64 {
        self.mem_total_kib.saturating_mul(KIB)
    }

    #[must_use]
    pub const fn mem_available_bytes(&self) -> u64 {
        self.mem_available_kib.saturating_mul(KIB)
    }

    #[must_use]
    pub const fn swap_total_bytes(&self) -> u64 {
        self.swap_total_kib.saturating_mul(KIB)
    }

    #[must_use]
    pub const fn swap_free_bytes(&self) -> u64 {
        self.swap_free_kib.saturating_mul(KIB)
    }

    #[must_use]
    pub const fn swap_used_bytes(&self) -> u64 {
        self.swap_total_bytes()
            .saturating_sub(self.swap_free_bytes())
    }

    /// `MemAvailable / MemTotal` in `0.0..=1.0`.
    #[must_use]
    pub fn available_ratio(&self) -> f64 {
        if self.mem_total_kib == 0 {
            return 0.0;
        }
        (self.mem_available_kib as f64 / self.mem_total_kib as f64).clamp(0.0, 1.0)
    }

    /// `MemAvailable / MemTotal` as a percentage (`0.0..=100.0`).
    #[must_use]
    pub fn available_pct(&self) -> f64 {
        self.available_ratio() * 100.0
    }
}

/// Parsed `/sys/block/zram*/mm_stat` device metrics (`docs/memory.md` §4.1 & §7.2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZramDeviceSample {
    pub device: String,
    pub comp_algorithm: Option<String>,
    pub disksize_bytes: Option<u64>,
    pub backing_dev: Option<String>,
    pub orig_data_size_bytes: u64,
    pub compr_data_size_bytes: u64,
    pub mem_used_total_bytes: u64,
    pub mem_limit_bytes: u64,
    pub mem_used_max_bytes: u64,
    pub same_pages: u64,
    pub pages_compacted: u64,
    pub huge_pages: Option<u64>,
    pub huge_pages_since: Option<u64>,
}

impl ZramDeviceSample {
    /// Payload compression ratio `orig_data_size / compr_data_size`.
    #[must_use]
    pub fn compression_ratio(&self) -> Option<f64> {
        (self.compr_data_size_bytes > 0)
            .then(|| self.orig_data_size_bytes as f64 / self.compr_data_size_bytes as f64)
    }

    /// Effective compression ratio `orig_data_size / mem_used_total` including zsmalloc overhead.
    #[must_use]
    pub fn effective_compression_ratio(&self) -> Option<f64> {
        (self.mem_used_total_bytes > 0)
            .then(|| self.orig_data_size_bytes as f64 / self.mem_used_total_bytes as f64)
    }

    /// Remaining logical capacity on this zram block device, if `disksize_bytes` is known.
    #[must_use]
    pub fn free_logical_bytes(&self) -> Option<u64> {
        self.disksize_bytes
            .map(|disk| disk.saturating_sub(self.orig_data_size_bytes))
    }

    /// Whether a disk writeback backing device is configured (relevant to §4.3 safety).
    #[must_use]
    pub fn has_disk_backing(&self) -> bool {
        self.backing_dev
            .as_deref()
            .map(str::trim)
            .is_some_and(|b| !b.is_empty() && !b.eq_ignore_ascii_case("none"))
    }
}

/// Cgroup v2 limit value (`max` or explicit byte cap).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CgroupLimit {
    Max,
    Bytes(u64),
}

impl CgroupLimit {
    #[must_use]
    pub const fn as_bytes(self) -> Option<u64> {
        match self {
            Self::Max => None,
            Self::Bytes(b) => Some(b),
        }
    }
}

/// Counters from cgroup v2 `memory.events` or `memory.events.local`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupMemoryEvents {
    pub low: u64,
    pub high: u64,
    pub max: u64,
    pub oom: u64,
    pub oom_kill: u64,
    pub oom_group_kill: u64,
}

/// Cgroup v2 memory accounting sample (`docs/memory.md` §4.1 & §7.2).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CgroupMemorySample {
    pub cgroup_path: String,
    pub memory_current_bytes: Option<u64>,
    pub memory_peak_bytes: Option<u64>,
    pub memory_low: Option<CgroupLimit>,
    pub memory_high: Option<CgroupLimit>,
    pub memory_max: Option<CgroupLimit>,
    pub memory_swap_current_bytes: Option<u64>,
    pub memory_swap_max: Option<CgroupLimit>,
    pub events: Option<CgroupMemoryEvents>,
    pub events_local: Option<CgroupMemoryEvents>,
    pub pressure: Option<PsiMemorySample>,
}

impl CgroupMemorySample {
    /// Remaining bytes before `memory.high` throttling (`memory.high - memory.current`).
    #[must_use]
    pub fn high_headroom_bytes(&self) -> Option<u64> {
        let high = self.memory_high.and_then(CgroupLimit::as_bytes)?;
        let current = self.memory_current_bytes?;
        Some(high.saturating_sub(current))
    }

    /// Remaining bytes before `memory.max` hard limit / OOM (`memory.max - memory.current`).
    #[must_use]
    pub fn max_headroom_bytes(&self) -> Option<u64> {
        let max = self.memory_max.and_then(CgroupLimit::as_bytes)?;
        let current = self.memory_current_bytes?;
        Some(max.saturating_sub(current))
    }

    /// Tightest finite limit (`min(memory.high, memory.max)` when finite).
    #[must_use]
    pub fn binding_limit_bytes(&self) -> Option<u64> {
        match (
            self.memory_high.and_then(CgroupLimit::as_bytes),
            self.memory_max.and_then(CgroupLimit::as_bytes),
        ) {
            (Some(h), Some(m)) => Some(h.min(m)),
            (Some(h), None) => Some(h),
            (None, Some(m)) => Some(m),
            (None, None) => None,
        }
    }

    /// Remaining bytes under the tightest finite cgroup limit.
    #[must_use]
    pub fn binding_headroom_bytes(&self) -> Option<u64> {
        let limit = self.binding_limit_bytes()?;
        let current = self.memory_current_bytes?;
        Some(limit.saturating_sub(current))
    }

    /// Remaining headroom ratio against the binding cgroup limit (`0.0..=1.0`).
    #[must_use]
    pub fn headroom_ratio(&self) -> Option<f64> {
        let limit = self.binding_limit_bytes()?;
        if limit == 0 {
            return Some(0.0);
        }
        let headroom = self.binding_headroom_bytes()?;
        Some((headroom as f64 / limit as f64).clamp(0.0, 1.0))
    }
}

/// Complete host + cgroup + zram + PSI telemetry snapshot sampled at one monotonic instant.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SystemMemorySample {
    pub sampled_at_monotonic: Duration,
    pub page_size_bytes: u64,
    pub meminfo: Option<MemInfoSample>,
    pub host_psi: Option<PsiMemorySample>,
    pub zram: Vec<ZramDeviceSample>,
    pub cgroup: Option<CgroupMemorySample>,
    /// Explicitly lists unavailable/unreadable kernel interfaces instead of silent zeros.
    pub unavailable_interfaces: Vec<String>,
}

impl SystemMemorySample {
    /// Compute zram-aware, cgroup-aware effective memory headroom from this sample.
    #[must_use]
    pub fn effective_headroom(&self) -> EffectiveHeadroom {
        EffectiveHeadroom::compute(self)
    }
}

/// Zram-aware and cgroup-aware memory headroom summary derived from a [`SystemMemorySample`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EffectiveHeadroom {
    pub mem_total_bytes: u64,
    pub mem_available_bytes: u64,
    /// Raw host `MemAvailable / MemTotal` (`0.0..=1.0`).
    pub raw_available_ratio: f64,
    /// Aggregate uncompressed bytes stored in zram.
    pub zram_orig_bytes: u64,
    /// Aggregate compressed payload bytes stored in zram.
    pub zram_compr_bytes: u64,
    /// Aggregate physical memory allocated by zram (including zsmalloc overhead).
    pub zram_mem_used_bytes: u64,
    /// Aggregate payload compression ratio (`orig_data_size / compr_data_size`).
    pub zram_compression_ratio: Option<f64>,
    /// Aggregate effective compression ratio (`orig_data_size / mem_used_total`).
    pub zram_effective_ratio: Option<f64>,
    /// Remaining logical zram capacity across active zram devices.
    pub zram_free_logical_bytes: u64,
    /// Conservative physical-headroom credit for healthy zram compression capacity.
    /// Zero when physical RAM is critically low (`< 4%`) or no beneficial compression exists.
    pub zram_headroom_credit_bytes: u64,
    /// Penalty applied when swap/zram is nearly saturated (`< 10%` free).
    pub zram_saturation_penalty_bytes: u64,
    /// Remaining cgroup headroom before `memory.high` throttling (`memory.high - memory.current`).
    pub cgroup_high_headroom_bytes: Option<u64>,
    /// Remaining cgroup headroom before `memory.max` OOM (`memory.max - memory.current`).
    pub cgroup_max_headroom_bytes: Option<u64>,
    /// Remaining ratio against the tightest finite cgroup limit (`0.0..=1.0`).
    pub cgroup_headroom_ratio: Option<f64>,
    /// Effective available bytes after accounting for zram and tightest cgroup limit.
    pub effective_available_bytes: u64,
    /// Effective headroom ratio (`0.0..=1.0`) consumed by the pressure state machine.
    pub effective_available_ratio: f64,
    /// Host PSI `some avg10` percentage.
    pub host_psi_some_avg10: Option<f64>,
    /// Host PSI `full avg10` percentage.
    pub host_psi_full_avg10: Option<f64>,
    /// Cgroup PSI `some avg10` percentage.
    pub cgroup_psi_some_avg10: Option<f64>,
    /// Cgroup PSI `full avg10` percentage.
    pub cgroup_psi_full_avg10: Option<f64>,
    /// Effective `some avg10` percentage (`max(host, cgroup)`).
    pub psi_some_avg10: f64,
    /// Effective `full avg10` percentage (`max(host, cgroup)`).
    pub psi_full_avg10: f64,
    /// `true` when cgroup headroom or cgroup PSI is tighter/higher than host metrics
    /// (distinguishing local slice pressure from global machine pressure per §4.2).
    pub cgroup_constrained: bool,
}

impl EffectiveHeadroom {
    /// Compute zram-aware and cgroup-aware effective headroom from a telemetry sample.
    #[must_use]
    pub fn compute(sample: &SystemMemorySample) -> Self {
        let (mem_total_bytes, mem_available_bytes, raw_available_ratio, swap_total, swap_free) =
            match sample.meminfo {
                Some(m) => (
                    m.mem_total_bytes(),
                    m.mem_available_bytes(),
                    m.available_ratio(),
                    m.swap_total_bytes(),
                    m.swap_free_bytes(),
                ),
                None => (0, 0, 0.0, 0, 0),
            };

        let mut zram_orig_bytes = 0u64;
        let mut zram_compr_bytes = 0u64;
        let mut zram_mem_used_bytes = 0u64;
        let mut zram_free_logical_bytes = 0u64;
        let mut saw_disksize = false;

        for z in &sample.zram {
            zram_orig_bytes = zram_orig_bytes.saturating_add(z.orig_data_size_bytes);
            zram_compr_bytes = zram_compr_bytes.saturating_add(z.compr_data_size_bytes);
            zram_mem_used_bytes = zram_mem_used_bytes.saturating_add(z.mem_used_total_bytes);
            if let Some(free_logical) = z.free_logical_bytes() {
                saw_disksize = true;
                zram_free_logical_bytes = zram_free_logical_bytes.saturating_add(free_logical);
            }
        }
        if !sample.zram.is_empty() && !saw_disksize {
            zram_free_logical_bytes = swap_free;
        }

        let zram_compression_ratio =
            (zram_compr_bytes > 0).then(|| zram_orig_bytes as f64 / zram_compr_bytes as f64);
        let zram_effective_ratio =
            (zram_mem_used_bytes > 0).then(|| zram_orig_bytes as f64 / zram_mem_used_bytes as f64);

        // Zram headroom credit:
        // - Only granted when physical RAM is above the 4% Critical floor so zram
        //   never masks acute physical RAM exhaustion.
        // - Uses observed `orig_data_size / compr_data_size` ratio (> 1.2x) to estimate
        //   the physical savings fraction `(1 - 1/ratio)` on remaining logical zram
        //   capacity, conservatively bounded to at most 25% of current `MemAvailable`.
        let zram_headroom_credit_bytes = if raw_available_ratio >= 0.04
            && zram_free_logical_bytes > 0
            && let Some(ratio) = zram_compression_ratio
            && ratio > 1.2
        {
            let savings_fraction = (1.0 - (1.0 / ratio)).clamp(0.0, 0.75);
            let raw_credit = (zram_free_logical_bytes as f64 * savings_fraction * 0.25) as u64;
            let cap = mem_available_bytes / 4;
            raw_credit.min(cap)
        } else {
            0
        };

        // If swap/zram is present and nearly exhausted (< 10% free), apply a small
        // headroom penalty so pressure escalates before swap allocation stalls.
        let zram_saturation_penalty_bytes = if swap_total > 0 {
            let swap_free_ratio = swap_free as f64 / swap_total as f64;
            if swap_free_ratio < 0.10 {
                let deficit_factor = ((0.10 - swap_free_ratio) / 0.10).clamp(0.0, 1.0);
                ((mem_available_bytes as f64) * 0.15 * deficit_factor) as u64
            } else {
                0
            }
        } else {
            0
        };

        let host_effective_available_bytes = mem_available_bytes
            .saturating_add(zram_headroom_credit_bytes)
            .saturating_sub(zram_saturation_penalty_bytes)
            .min(mem_total_bytes);
        let host_effective_ratio = if mem_total_bytes > 0 {
            (host_effective_available_bytes as f64 / mem_total_bytes as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let cgroup_high_headroom_bytes = sample
            .cgroup
            .as_ref()
            .and_then(CgroupMemorySample::high_headroom_bytes);
        let cgroup_max_headroom_bytes = sample
            .cgroup
            .as_ref()
            .and_then(CgroupMemorySample::max_headroom_bytes);
        let cgroup_binding_headroom = sample
            .cgroup
            .as_ref()
            .and_then(CgroupMemorySample::binding_headroom_bytes);
        let cgroup_headroom_ratio = sample
            .cgroup
            .as_ref()
            .and_then(CgroupMemorySample::headroom_ratio);

        let mut cgroup_constrained = false;
        let effective_available_bytes = match cgroup_binding_headroom {
            Some(cg_avail) if mem_total_bytes == 0 || cg_avail < host_effective_available_bytes => {
                cgroup_constrained = true;
                cg_avail
            }
            _ => host_effective_available_bytes,
        };
        let effective_available_ratio = match cgroup_headroom_ratio {
            Some(cg_ratio) if mem_total_bytes == 0 || cg_ratio < host_effective_ratio => {
                cgroup_constrained = true;
                cg_ratio
            }
            _ => host_effective_ratio,
        };

        let host_psi_some_avg10 = sample.host_psi.and_then(|p| p.some.map(|m| m.avg10));
        let host_psi_full_avg10 = sample.host_psi.and_then(|p| p.full.map(|m| m.avg10));
        let cgroup_psi_some_avg10 = sample
            .cgroup
            .as_ref()
            .and_then(|c| c.pressure)
            .and_then(|p| p.some.map(|m| m.avg10));
        let cgroup_psi_full_avg10 = sample
            .cgroup
            .as_ref()
            .and_then(|c| c.pressure)
            .and_then(|p| p.full.map(|m| m.avg10));

        if cgroup_psi_some_avg10.unwrap_or(0.0) > host_psi_some_avg10.unwrap_or(0.0)
            || cgroup_psi_full_avg10.unwrap_or(0.0) > host_psi_full_avg10.unwrap_or(0.0)
        {
            cgroup_constrained = true;
        }

        let psi_some_avg10 = host_psi_some_avg10
            .unwrap_or(0.0)
            .max(cgroup_psi_some_avg10.unwrap_or(0.0));
        let psi_full_avg10 = host_psi_full_avg10
            .unwrap_or(0.0)
            .max(cgroup_psi_full_avg10.unwrap_or(0.0));

        Self {
            mem_total_bytes,
            mem_available_bytes,
            raw_available_ratio,
            zram_orig_bytes,
            zram_compr_bytes,
            zram_mem_used_bytes,
            zram_compression_ratio,
            zram_effective_ratio,
            zram_free_logical_bytes,
            zram_headroom_credit_bytes,
            zram_saturation_penalty_bytes,
            cgroup_high_headroom_bytes,
            cgroup_max_headroom_bytes,
            cgroup_headroom_ratio,
            effective_available_bytes,
            effective_available_ratio,
            host_psi_some_avg10,
            host_psi_full_avg10,
            cgroup_psi_some_avg10,
            cgroup_psi_full_avg10,
            psi_some_avg10,
            psi_full_avg10,
            cgroup_constrained,
        }
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust Linux sysfs / procfs / cgroup v2 parsers
// ---------------------------------------------------------------------------

/// Parse `/proc/pressure/memory` or cgroup v2 `memory.pressure`.
#[must_use]
pub fn parse_psi_memory(content: &str) -> PsiMemorySample {
    let mut out = PsiMemorySample::default();
    for line in content.lines() {
        let mut tokens = line.split_ascii_whitespace();
        let Some(kind) = tokens.next() else {
            continue;
        };
        if kind != "some" && kind != "full" {
            continue;
        }
        let mut metric = PsiMetric::default();
        let mut saw_any = false;
        for token in tokens {
            let Some((k, v)) = token.split_once('=') else {
                continue;
            };
            match k {
                "avg10" => {
                    if let Ok(x) = v.parse::<f64>() {
                        metric.avg10 = x;
                        saw_any = true;
                    }
                }
                "avg60" => {
                    if let Ok(x) = v.parse::<f64>() {
                        metric.avg60 = x;
                        saw_any = true;
                    }
                }
                "avg300" => {
                    if let Ok(x) = v.parse::<f64>() {
                        metric.avg300 = x;
                        saw_any = true;
                    }
                }
                "total" => {
                    if let Ok(x) = v.parse::<u64>() {
                        metric.total_us = x;
                        saw_any = true;
                    }
                }
                _ => {}
            }
        }
        if saw_any {
            if kind == "some" {
                out.some = Some(metric);
            } else {
                out.full = Some(metric);
            }
        }
    }
    out
}

/// Parse `/proc/meminfo` into a [`MemInfoSample`].
#[must_use]
pub fn parse_meminfo(content: &str) -> Option<MemInfoSample> {
    let mut out = MemInfoSample::default();
    let mut saw_total = false;
    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(num) = rest
            .split_ascii_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        match key.trim() {
            "MemTotal" => {
                out.mem_total_kib = num;
                saw_total = true;
            }
            "MemFree" => out.mem_free_kib = num,
            "MemAvailable" => out.mem_available_kib = num,
            "Buffers" => out.buffers_kib = num,
            "Cached" => out.cached_kib = num,
            "Shmem" => out.shmem_kib = num,
            "SwapTotal" => out.swap_total_kib = num,
            "SwapFree" => out.swap_free_kib = num,
            _ => {}
        }
    }
    if !saw_total || out.mem_total_kib == 0 {
        return None;
    }
    Some(out)
}

/// Parse the active compression algorithm from `/sys/block/zram*/comp_algorithm`
/// (e.g. `[lzo-rle] lzo zstd` -> `Some("lzo-rle")`).
#[must_use]
pub fn parse_zram_comp_algorithm(content: &str) -> Option<String> {
    for token in content.split_ascii_whitespace() {
        if let Some(inner) = token.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
            && !inner.is_empty()
        {
            return Some(inner.to_owned());
        }
    }
    None
}

/// Parse `/sys/block/zram*/mm_stat` (7 to 9 whitespace-separated columns).
#[must_use]
pub fn parse_zram_mm_stat(
    device: &str,
    content: &str,
    comp_algorithm: Option<String>,
    disksize_bytes: Option<u64>,
    backing_dev: Option<String>,
) -> Option<ZramDeviceSample> {
    let nums: Vec<u64> = content
        .split_ascii_whitespace()
        .map(|t| t.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    if nums.len() < 7 {
        return None;
    }
    Some(ZramDeviceSample {
        device: device.to_owned(),
        comp_algorithm,
        disksize_bytes,
        backing_dev,
        orig_data_size_bytes: nums[0],
        compr_data_size_bytes: nums[1],
        mem_used_total_bytes: nums[2],
        mem_limit_bytes: nums[3],
        mem_used_max_bytes: nums[4],
        same_pages: nums[5],
        pages_compacted: nums[6],
        huge_pages: nums.get(7).copied(),
        huge_pages_since: nums.get(8).copied(),
    })
}

/// Extract the unified cgroup v2 relative path (`0::<path>`) from `/proc/<pid>/cgroup`.
#[must_use]
pub fn parse_cgroup_v2_path(content: &str) -> Option<String> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Parse a cgroup v2 limit file (`memory.low`, `memory.high`, `memory.max`, `memory.swap.max`).
#[must_use]
pub fn parse_cgroup_limit(content: &str) -> Option<CgroupLimit> {
    let trimmed = content.trim();
    if trimmed == "max" {
        Some(CgroupLimit::Max)
    } else {
        trimmed.parse::<u64>().ok().map(CgroupLimit::Bytes)
    }
}

/// Parse cgroup v2 `memory.events` or `memory.events.local`.
#[must_use]
pub fn parse_cgroup_memory_events(content: &str) -> CgroupMemoryEvents {
    let mut out = CgroupMemoryEvents::default();
    for line in content.lines() {
        let mut parts = line.split_ascii_whitespace();
        let (Some(k), Some(v)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(n) = v.parse::<u64>() else {
            continue;
        };
        match k {
            "low" => out.low = n,
            "high" => out.high = n,
            "max" => out.max = n,
            "oom" => out.oom = n,
            "oom_kill" => out.oom_kill = n,
            "oom_group_kill" => out.oom_group_kill = n,
            _ => {}
        }
    }
    out
}

/// Read all active `zram*` device stats from a sysfs block directory (typically `/sys/block`).
#[must_use]
pub fn read_zram_devices_from_root(sys_block_root: &Path) -> Vec<ZramDeviceSample> {
    let Ok(entries) = fs::read_dir(sys_block_root) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("zram") {
            continue;
        }
        let dir = entry.path();
        let Ok(mm_stat) = fs::read_to_string(dir.join("mm_stat")) else {
            continue;
        };
        let comp_alg = fs::read_to_string(dir.join("comp_algorithm"))
            .ok()
            .and_then(|s| parse_zram_comp_algorithm(&s));
        let disksize = fs::read_to_string(dir.join("disksize"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());
        let backing_dev = fs::read_to_string(dir.join("backing_dev"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(parsed) = parse_zram_mm_stat(&name, &mm_stat, comp_alg, disksize, backing_dev) {
            devices.push(parsed);
        }
    }
    devices.sort_by(|a, b| a.device.cmp(&b.device));
    devices
}

/// Read cgroup v2 memory accounting files from `cgroup_dir`.
#[must_use]
pub fn read_cgroup_memory_dir(cgroup_path: &str, cgroup_dir: &Path) -> Option<CgroupMemorySample> {
    if !cgroup_dir.is_dir() {
        return None;
    }
    let read_u64 = |name: &str| -> Option<u64> {
        fs::read_to_string(cgroup_dir.join(name))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
    };
    let read_limit = |name: &str| -> Option<CgroupLimit> {
        fs::read_to_string(cgroup_dir.join(name))
            .ok()
            .and_then(|s| parse_cgroup_limit(&s))
    };
    let sample = CgroupMemorySample {
        cgroup_path: cgroup_path.to_owned(),
        memory_current_bytes: read_u64("memory.current"),
        memory_peak_bytes: read_u64("memory.peak"),
        memory_low: read_limit("memory.low"),
        memory_high: read_limit("memory.high"),
        memory_max: read_limit("memory.max"),
        memory_swap_current_bytes: read_u64("memory.swap.current"),
        memory_swap_max: read_limit("memory.swap.max"),
        events: fs::read_to_string(cgroup_dir.join("memory.events"))
            .ok()
            .map(|s| parse_cgroup_memory_events(&s)),
        events_local: fs::read_to_string(cgroup_dir.join("memory.events.local"))
            .ok()
            .map(|s| parse_cgroup_memory_events(&s)),
        pressure: fs::read_to_string(cgroup_dir.join("memory.pressure"))
            .ok()
            .map(|s| parse_psi_memory(&s)),
    };
    let has_any = sample.memory_current_bytes.is_some()
        || sample.memory_high.is_some()
        || sample.memory_max.is_some()
        || sample.pressure.is_some()
        || sample.events.is_some();
    has_any.then_some(sample)
}

// ---------------------------------------------------------------------------
// Injectable SystemMemorySource trait + Linux & Mock implementations
// ---------------------------------------------------------------------------

/// Injectable telemetry source consumed by [`crate::RamEngine`].
pub trait SystemMemorySource: Send + Sync + std::fmt::Debug {
    /// Collect a point-in-time host/cgroup/zram/PSI memory sample.
    fn sample(&self, now_monotonic: Duration) -> SystemMemorySample;
}

/// Real Linux procfs/sysfs/cgroup v2 memory source.
///
/// Supports overriding root directories via [`LinuxMemorySource::with_roots`] so
/// filesystem readers can be unit-tested deterministically without host state.
#[derive(Clone, Debug)]
pub struct LinuxMemorySource {
    proc_root: PathBuf,
    sys_block_root: PathBuf,
    cgroup_root: PathBuf,
    explicit_cgroup_path: Option<String>,
    page_size_bytes: u64,
}

impl Default for LinuxMemorySource {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxMemorySource {
    /// Construct a real Linux sampler targeting `/proc`, `/sys/block`, and
    /// `/sys/fs/cgroup`, auto-discovering the current process's cgroup v2 path.
    #[must_use]
    pub fn new() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            sys_block_root: PathBuf::from("/sys/block"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            explicit_cgroup_path: None,
            page_size_bytes: runtime_page_size_bytes(),
        }
    }

    /// Construct a real Linux sampler bound to a specific cgroup v2 relative path
    /// (e.g. `/user.slice/user-1000.slice/user@1000.service/app.slice/app-omasium-human.slice`).
    #[must_use]
    pub fn for_cgroup(cgroup_rel_path: impl Into<String>) -> Self {
        Self {
            explicit_cgroup_path: Some(cgroup_rel_path.into()),
            ..Self::new()
        }
    }

    /// Construct a sampler with custom procfs/sysfs/cgroupfs root directories.
    #[must_use]
    pub fn with_roots(
        proc_root: impl Into<PathBuf>,
        sys_block_root: impl Into<PathBuf>,
        cgroup_root: impl Into<PathBuf>,
        explicit_cgroup_path: Option<String>,
    ) -> Self {
        Self {
            proc_root: proc_root.into(),
            sys_block_root: sys_block_root.into(),
            cgroup_root: cgroup_root.into(),
            explicit_cgroup_path,
            page_size_bytes: runtime_page_size_bytes(),
        }
    }

    fn resolve_cgroup_rel_path(&self) -> Option<String> {
        if let Some(ref p) = self.explicit_cgroup_path {
            return Some(p.clone());
        }
        let self_cgroup = self.proc_root.join("self").join("cgroup");
        fs::read_to_string(self_cgroup)
            .ok()
            .and_then(|s| parse_cgroup_v2_path(&s))
    }
}

impl SystemMemorySource for LinuxMemorySource {
    fn sample(&self, now_monotonic: Duration) -> SystemMemorySample {
        let mut unavailable = Vec::new();

        let meminfo = fs::read_to_string(self.proc_root.join("meminfo"))
            .ok()
            .and_then(|s| parse_meminfo(&s));
        if meminfo.is_none() {
            unavailable.push("proc/meminfo".to_owned());
        }

        let host_psi = fs::read_to_string(self.proc_root.join("pressure").join("memory"))
            .ok()
            .map(|s| parse_psi_memory(&s))
            .filter(|p| p.some.is_some() || p.full.is_some());
        if host_psi.is_none() {
            unavailable.push("proc/pressure/memory".to_owned());
        }

        let zram = read_zram_devices_from_root(&self.sys_block_root);

        let cgroup = match self.resolve_cgroup_rel_path() {
            Some(rel_path) => {
                let stripped = rel_path.trim_start_matches('/');
                let dir = if stripped.is_empty() {
                    self.cgroup_root.clone()
                } else {
                    self.cgroup_root.join(stripped)
                };
                let cg = read_cgroup_memory_dir(&rel_path, &dir);
                if cg.is_none() {
                    unavailable.push(format!("cgroup:{rel_path}"));
                }
                cg
            }
            None => {
                unavailable.push("cgroup:self".to_owned());
                None
            }
        };

        SystemMemorySample {
            sampled_at_monotonic: now_monotonic,
            page_size_bytes: self.page_size_bytes,
            meminfo,
            host_psi,
            zram,
            cgroup,
            unavailable_interfaces: unavailable,
        }
    }
}

#[derive(Debug)]
struct MockSourceState {
    current: SystemMemorySample,
    queue: VecDeque<SystemMemorySample>,
}

/// Deterministic injectable [`SystemMemorySource`] for headless testing.
#[derive(Debug)]
pub struct MockMemorySource {
    inner: Mutex<MockSourceState>,
}

impl MockMemorySource {
    /// Construct a mock source always returning `initial` until updated.
    #[must_use]
    pub fn new(initial: SystemMemorySample) -> Self {
        Self {
            inner: Mutex::new(MockSourceState {
                current: initial,
                queue: VecDeque::new(),
            }),
        }
    }

    /// Construct a mock source seeded with a scripted sequence of samples.
    /// Once the sequence drains, the final sample continues to be returned.
    #[must_use]
    pub fn with_sequence(samples: impl IntoIterator<Item = SystemMemorySample>) -> Self {
        let mut queue: VecDeque<SystemMemorySample> = samples.into_iter().collect();
        let current = queue.pop_front().unwrap_or_default();
        Self {
            inner: Mutex::new(MockSourceState { current, queue }),
        }
    }

    /// Build a realistic healthy 16 GiB Asahi ARM64 (`16 KiB` pages, `/dev/zram0` `lzo-rle`) sample.
    #[must_use]
    pub fn sample_asahi_16gib(
        available_ratio: f64,
        psi_some_avg10: f64,
        psi_full_avg10: f64,
    ) -> SystemMemorySample {
        let total_kib = 15_948_800u64; // Measured M1 Pro MemTotal from docs/phase-3-ram-probes.md
        let avail_kib = ((total_kib as f64) * available_ratio.clamp(0.0, 1.0)) as u64;
        let swap_total_kib = 7_974_384u64;
        let swap_used_kib = 1_500_000u64;
        let orig = swap_used_kib * KIB;
        // Measured ~2.88x payload compression ratio on Asahi lzo-rle.
        let compr = (orig as f64 / 2.88) as u64;
        let mem_used = (orig as f64 / 2.79) as u64;
        SystemMemorySample {
            sampled_at_monotonic: Duration::ZERO,
            page_size_bytes: 16_384,
            meminfo: Some(MemInfoSample {
                mem_total_kib: total_kib,
                mem_free_kib: avail_kib / 2,
                mem_available_kib: avail_kib,
                buffers_kib: 120_000,
                cached_kib: 2_400_000,
                shmem_kib: 240_000,
                swap_total_kib,
                swap_free_kib: swap_total_kib.saturating_sub(swap_used_kib),
            }),
            host_psi: Some(PsiMemorySample::new(psi_some_avg10, 0, psi_full_avg10, 0)),
            zram: vec![ZramDeviceSample {
                device: "zram0".to_owned(),
                comp_algorithm: Some("lzo-rle".to_owned()),
                disksize_bytes: Some(swap_total_kib * KIB),
                backing_dev: Some("none".to_owned()),
                orig_data_size_bytes: orig,
                compr_data_size_bytes: compr,
                mem_used_total_bytes: mem_used,
                mem_limit_bytes: 0,
                mem_used_max_bytes: mem_used,
                same_pages: 12_000,
                pages_compacted: 1024,
                huge_pages: Some(320),
                huge_pages_since: Some(320),
            }],
            cgroup: None,
            unavailable_interfaces: Vec::new(),
        }
    }

    /// Construct a healthy 16 GiB Asahi ARM64 mock source (45% available, 0% PSI).
    #[must_use]
    pub fn asahi_16gib_normal() -> Self {
        Self::new(Self::sample_asahi_16gib(0.45, 0.0, 0.0))
    }

    /// Construct a mock source for a constrained 8 GiB x86_64 machine (`4 KiB` pages).
    #[must_use]
    pub fn constrained_8gib_normal() -> Self {
        let total_kib = 8 * 1024 * 1024;
        let avail_kib = (total_kib as f64 * 0.35) as u64;
        Self::new(SystemMemorySample {
            sampled_at_monotonic: Duration::ZERO,
            page_size_bytes: 4096,
            meminfo: Some(MemInfoSample {
                mem_total_kib: total_kib,
                mem_free_kib: avail_kib / 2,
                mem_available_kib: avail_kib,
                buffers_kib: 64_000,
                cached_kib: 1_024_000,
                shmem_kib: 128_000,
                swap_total_kib: 4 * 1024 * 1024,
                swap_free_kib: 3 * 1024 * 1024,
            }),
            host_psi: Some(PsiMemorySample::new(0.0, 0, 0.0, 0)),
            zram: Vec::new(),
            cgroup: None,
            unavailable_interfaces: Vec::new(),
        })
    }

    /// Construct a mock source for a 32 GiB workstation (`4 KiB` pages).
    #[must_use]
    pub fn workstation_32gib_normal() -> Self {
        let total_kib = 32 * 1024 * 1024;
        let avail_kib = (total_kib as f64 * 0.60) as u64;
        Self::new(SystemMemorySample {
            sampled_at_monotonic: Duration::ZERO,
            page_size_bytes: 4096,
            meminfo: Some(MemInfoSample {
                mem_total_kib: total_kib,
                mem_free_kib: avail_kib / 2,
                mem_available_kib: avail_kib,
                buffers_kib: 256_000,
                cached_kib: 6 * 1024 * 1024,
                shmem_kib: 512_000,
                swap_total_kib: 8 * 1024 * 1024,
                swap_free_kib: 8 * 1024 * 1024,
            }),
            host_psi: Some(PsiMemorySample::new(0.0, 0, 0.0, 0)),
            zram: Vec::new(),
            cgroup: None,
            unavailable_interfaces: Vec::new(),
        })
    }

    /// Replace the active sample and clear any queued sequence.
    pub fn set_sample(&self, sample: SystemMemorySample) {
        let mut guard = self.inner.lock().expect("mock memory source lock poisoned");
        guard.queue.clear();
        guard.current = sample;
    }

    /// Append samples to the scripted sequence.
    pub fn push_samples(&self, samples: impl IntoIterator<Item = SystemMemorySample>) {
        let mut guard = self.inner.lock().expect("mock memory source lock poisoned");
        guard.queue.extend(samples);
    }

    /// Mutate the current sample in place (useful for stepping PSI or headroom during tests).
    pub fn update_current(&self, f: impl FnOnce(&mut SystemMemorySample)) {
        let mut guard = self.inner.lock().expect("mock memory source lock poisoned");
        f(&mut guard.current);
    }
}

impl SystemMemorySource for MockMemorySource {
    fn sample(&self, now_monotonic: Duration) -> SystemMemorySample {
        let mut guard = self.inner.lock().expect("mock memory source lock poisoned");
        if let Some(next) = guard.queue.pop_front() {
            guard.current = next;
        }
        let mut out = guard.current.clone();
        out.sampled_at_monotonic = now_monotonic;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_psi_meminfo_zram_and_cgroup_files() {
        let psi = parse_psi_memory(
            "some avg10=7.50 avg60=4.20 avg300=1.10 total=1450000\n\
             full avg10=2.25 avg60=1.00 avg300=0.50 total=320000\n",
        );
        assert!((psi.some_avg10() - 7.50).abs() < 1e-6);
        assert!((psi.full_avg10() - 2.25).abs() < 1e-6);
        assert_eq!(psi.some.unwrap().total_us, 1_450_000);
        assert_eq!(psi.full.unwrap().total_us, 320_000);

        let mem = parse_meminfo(
            "MemTotal:       15948800 kB\n\
             MemFree:         1024000 kB\n\
             MemAvailable:    2392320 kB\n\
             Buffers:          100000 kB\n\
             Cached:          1800000 kB\n\
             Shmem:            200000 kB\n\
             SwapTotal:       7974384 kB\n\
             SwapFree:        4652544 kB\n",
        )
        .expect("meminfo parsed");
        assert_eq!(mem.mem_total_kib, 15_948_800);
        assert!((mem.available_ratio() - 0.15).abs() < 1e-4);

        let alg = parse_zram_comp_algorithm("lzo [lzo-rle] lz4 zstd").unwrap();
        assert_eq!(alg, "lzo-rle");
        let zram = parse_zram_mm_stat(
            "zram0",
            "3401564160 1181098666 1219198976 0 1300000000 12000 500 300 200",
            Some(alg),
            Some(8_165_785_600),
            Some("none".to_owned()),
        )
        .expect("zram parsed");
        assert!((zram.compression_ratio().unwrap() - 2.88).abs() < 0.01);
        assert!((zram.effective_compression_ratio().unwrap() - 2.79).abs() < 0.01);
        assert!(!zram.has_disk_backing());

        assert_eq!(
            parse_cgroup_v2_path("0::/user.slice/user-1000.slice/app-omasium-human.slice"),
            Some("/user.slice/user-1000.slice/app-omasium-human.slice".to_owned())
        );
        assert_eq!(parse_cgroup_limit("max\n"), Some(CgroupLimit::Max));
        assert_eq!(
            parse_cgroup_limit("1073741824\n"),
            Some(CgroupLimit::Bytes(1_073_741_824))
        );
        let ev = parse_cgroup_memory_events("low 0\nhigh 12\nmax 3\noom 0\noom_kill 0\n");
        assert_eq!(ev.high, 12);
        assert_eq!(ev.max, 3);
    }

    #[test]
    fn linux_memory_source_reads_synthetic_filesystem_and_computes_cgroup_headroom() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proc_root = dir.path().join("proc");
        let sys_block = dir.path().join("sys/block");
        let cg_root = dir.path().join("sys/fs/cgroup");

        fs::create_dir_all(proc_root.join("pressure")).unwrap();
        fs::create_dir_all(proc_root.join("self")).unwrap();
        fs::create_dir_all(sys_block.join("zram0")).unwrap();
        let cg_rel = "/user.slice/app-omasium-human.slice";
        let cg_dir = cg_root.join("user.slice/app-omasium-human.slice");
        fs::create_dir_all(&cg_dir).unwrap();

        fs::write(
            proc_root.join("meminfo"),
            "MemTotal: 16777216 kB\nMemFree: 4194304 kB\nMemAvailable: 8388608 kB\nSwapTotal: 8388608 kB\nSwapFree: 6291456 kB\n",
        )
        .unwrap();
        fs::write(
            proc_root.join("pressure/memory"),
            "some avg10=1.20 avg60=0.80 avg300=0.40 total=10000\nfull avg10=0.10 avg60=0.05 avg300=0.00 total=500\n",
        )
        .unwrap();
        fs::write(proc_root.join("self/cgroup"), format!("0::{cg_rel}\n")).unwrap();
        fs::write(sys_block.join("zram0/comp_algorithm"), "[lzo-rle] zstd\n").unwrap();
        fs::write(sys_block.join("zram0/disksize"), format!("{}\n", 8 * GIB)).unwrap();
        fs::write(sys_block.join("zram0/backing_dev"), "none\n").unwrap();
        fs::write(
            sys_block.join("zram0/mm_stat"),
            format!(
                "{} {} {} 0 {} 100 10 5 2\n",
                2 * GIB,
                700 * MIB,
                740 * MIB,
                800 * MIB
            ),
        )
        .unwrap();

        // Constrain cgroup tighter than host: memory.high = 2 GiB, memory.current = 1.9 GiB (5% left).
        fs::write(cg_dir.join("memory.current"), format!("{}\n", 1945 * MIB)).unwrap();
        fs::write(cg_dir.join("memory.high"), format!("{}\n", 2048 * MIB)).unwrap();
        fs::write(cg_dir.join("memory.max"), format!("{}\n", 2560 * MIB)).unwrap();
        fs::write(
            cg_dir.join("memory.swap.current"),
            format!("{}\n", 64 * MIB),
        )
        .unwrap();
        fs::write(
            cg_dir.join("memory.events"),
            "low 0\nhigh 4\nmax 0\noom 0\noom_kill 0\n",
        )
        .unwrap();
        fs::write(
            cg_dir.join("memory.pressure"),
            "some avg10=12.50 avg60=4.00 avg300=1.00 total=250000\nfull avg10=3.50 avg60=1.00 avg300=0.20 total=70000\n",
        )
        .unwrap();

        let source = LinuxMemorySource::with_roots(&proc_root, &sys_block, &cg_root, None);
        let sample = source.sample(Duration::from_secs(10));
        assert!(sample.unavailable_interfaces.is_empty());

        let headroom = sample.effective_headroom();
        assert!(headroom.cgroup_constrained);
        assert_eq!(headroom.cgroup_high_headroom_bytes, Some(103 * MIB));
        assert!(headroom.effective_available_ratio < 0.06);
        assert!((headroom.psi_some_avg10 - 12.50).abs() < 1e-6);
        assert!((headroom.psi_full_avg10 - 3.50).abs() < 1e-6);
        assert!(headroom.zram_compression_ratio.unwrap() > 2.8);
    }

    #[test]
    fn zram_credit_never_masks_critical_physical_exhaustion() {
        let sample = MockMemorySource::sample_asahi_16gib(0.03, 0.0, 0.0);
        let headroom = sample.effective_headroom();
        assert_eq!(headroom.zram_headroom_credit_bytes, 0);
        assert!(headroom.effective_available_ratio < 0.04);
    }
}
