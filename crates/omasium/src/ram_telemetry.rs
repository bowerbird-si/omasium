//! Pure-Rust Linux RAM, cgroup v2, DRM GPU fdinfo, PSI, and zram telemetry
//! collector (`docs/memory.md` §7.2).
//!
//! Design invariants:
//! - Never double-count process mappings: enumerate the process tree once,
//!   pair each PID with its `/proc/<pid>/stat` start time to catch PID reuse,
//!   and sum `/proc/<pid>/smaps_rollup` fields across unique `(pid, starttime)`
//!   identities.
//! - Never double-count DRM GPU memory: deduplicate `/proc/<pid>/fdinfo/*`
//!   handles by `(driver, pdev, client_id)` per snapshot, flag handles with
//!   unresolved client identity, and never double-count deprecated `amdgpu`
//!   `drm-memory-*` aliases when modern `drm-resident-*` / `drm-total-*` keys
//!   are present.
//! - Never add DRM GPU residency into CPU PSS: report parallel measurements
//!   separately so shared DMA-BUF / shmem mappings are not misattributed.
//! - Mark missing or permission-denied interfaces explicitly as unavailable
//!   rather than reporting silent zeros.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Role classification for a process in a Chromium / CEF process tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRole {
    Browser,
    Zygote,
    Gpu,
    Utility,
    Renderer,
    Other,
}

/// Parsed fields from `/proc/<pid>/smaps_rollup` (all sizes in KiB).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmapsRollup {
    pub rss_kib: u64,
    pub pss_kib: u64,
    pub pss_dirty_kib: u64,
    pub pss_anon_kib: u64,
    pub pss_file_kib: u64,
    pub pss_shmem_kib: u64,
    pub shared_clean_kib: u64,
    pub shared_dirty_kib: u64,
    pub private_clean_kib: u64,
    pub private_dirty_kib: u64,
    pub referenced_kib: u64,
    pub anonymous_kib: u64,
    pub swap_kib: u64,
    pub swap_pss_kib: u64,
    pub locked_kib: u64,
}

impl SmapsRollup {
    pub fn saturating_add(&mut self, other: &Self) {
        self.rss_kib = self.rss_kib.saturating_add(other.rss_kib);
        self.pss_kib = self.pss_kib.saturating_add(other.pss_kib);
        self.pss_dirty_kib = self.pss_dirty_kib.saturating_add(other.pss_dirty_kib);
        self.pss_anon_kib = self.pss_anon_kib.saturating_add(other.pss_anon_kib);
        self.pss_file_kib = self.pss_file_kib.saturating_add(other.pss_file_kib);
        self.pss_shmem_kib = self.pss_shmem_kib.saturating_add(other.pss_shmem_kib);
        self.shared_clean_kib = self.shared_clean_kib.saturating_add(other.shared_clean_kib);
        self.shared_dirty_kib = self.shared_dirty_kib.saturating_add(other.shared_dirty_kib);
        self.private_clean_kib = self
            .private_clean_kib
            .saturating_add(other.private_clean_kib);
        self.private_dirty_kib = self
            .private_dirty_kib
            .saturating_add(other.private_dirty_kib);
        self.referenced_kib = self.referenced_kib.saturating_add(other.referenced_kib);
        self.anonymous_kib = self.anonymous_kib.saturating_add(other.anonymous_kib);
        self.swap_kib = self.swap_kib.saturating_add(other.swap_kib);
        self.swap_pss_kib = self.swap_pss_kib.saturating_add(other.swap_pss_kib);
        self.locked_kib = self.locked_kib.saturating_add(other.locked_kib);
    }
}

/// Selected fields parsed from `/proc/<pid>/stat`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcStat {
    pub pid: u32,
    pub comm: String,
    pub ppid: i32,
    pub utime_ticks: u64,
    pub stime_ticks: u64,
    pub starttime_ticks: u64,
}

/// Sandbox isolation indicators parsed from `/proc/<pid>/status` and `/proc/<pid>/ns/*`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxStatus {
    pub no_new_privs: Option<bool>,
    pub seccomp_mode: Option<u32>,
    pub seccomp_filters: Option<u32>,
    pub cap_eff_zero: Option<bool>,
    pub isolated_pid_ns: Option<bool>,
    pub isolated_user_ns: Option<bool>,
    pub isolated_net_ns: Option<bool>,
}

impl SandboxStatus {
    /// True when standard Chromium Linux renderer sandbox invariants hold:
    /// `NoNewPrivs=1`, `Seccomp=2` (BPF filter mode), `Seccomp_filters > 0`,
    /// zero effective capabilities, and distinct PID/user/net namespaces from
    /// the browser host.
    pub fn is_sandboxed_renderer(&self) -> bool {
        self.no_new_privs == Some(true)
            && self.seccomp_mode == Some(2)
            && self.seccomp_filters.is_some_and(|n| n > 0)
            && self.cap_eff_zero == Some(true)
            && self.isolated_pid_ns == Some(true)
            && self.isolated_user_ns == Some(true)
            && self.isolated_net_ns == Some(true)
    }
}

/// Telemetry for a single process in the tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessMemoryEntry {
    pub pid: u32,
    pub ppid: i32,
    pub starttime_ticks: u64,
    pub comm: String,
    pub role: ProcessRole,
    pub utility_sub_type: Option<String>,
    pub smaps: SmapsRollup,
    pub cpu_ticks: u64,
    pub thread_count: u32,
    pub open_fds: Option<u32>,
    pub sandbox: SandboxStatus,
}

/// Role-level aggregate across processes sharing a [`ProcessRole`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleMemorySummary {
    pub count: u32,
    pub smaps: SmapsRollup,
}

/// Deduplicated process-tree memory snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessTreeSnapshot {
    pub root_pid: u32,
    pub total_processes_discovered: u32,
    pub readable_processes: u32,
    pub unreadable_or_exited_pids: Vec<u32>,
    /// Unique unified cgroup v2 paths observed across all readable processes in the tree.
    /// More than 1 entry indicates a process escaped the parent cgroup (e.g., Chromium's
    /// D-Bus `StartTransientUnit` moving the browser PID into `app-org.chromium.Chromium-*.scope`).
    pub distinct_cgroups: Vec<String>,
    pub all_in_single_cgroup: bool,
    pub totals: SmapsRollup,
    pub by_role: BTreeMap<ProcessRole, RoleMemorySummary>,
    pub processes: Vec<ProcessMemoryEntry>,
}

impl ProcessTreeSnapshot {
    pub fn pss_mib(&self) -> f64 {
        kib_to_mib(self.totals.pss_kib)
    }

    pub fn private_dirty_mib(&self) -> f64 {
        kib_to_mib(self.totals.private_dirty_kib)
    }

    pub fn swap_pss_mib(&self) -> f64 {
        kib_to_mib(self.totals.swap_pss_kib)
    }

    pub fn rss_mib(&self) -> f64 {
        kib_to_mib(self.totals.rss_kib)
    }

    pub fn renderer_count(&self) -> u32 {
        self.by_role
            .get(&ProcessRole::Renderer)
            .map_or(0, |r| r.count)
    }

    pub fn renderer_pids(&self) -> Vec<u32> {
        self.processes
            .iter()
            .filter(|p| p.role == ProcessRole::Renderer)
            .map(|p| p.pid)
            .collect()
    }
}

/// Single PSI line (`some` or `full`) from `/proc/pressure/memory` or cgroup `memory.pressure`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PsiLine {
    pub avg10: f64,
    pub avg60: f64,
    pub avg300: f64,
    pub total_us: u64,
}

/// Parsed Linux PSI memory pressure record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PsiMemorySnapshot {
    pub some: Option<PsiLine>,
    pub full: Option<PsiLine>,
}

/// Cgroup v2 memory limit value (`max` or explicit byte count).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CgroupLimit {
    Max,
    Bytes(u64),
}

/// Selected counters from cgroup v2 `memory.stat`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupMemoryStat {
    pub anon_bytes: Option<u64>,
    pub file_bytes: Option<u64>,
    pub shmem_bytes: Option<u64>,
    pub kernel_bytes: Option<u64>,
    pub slab_bytes: Option<u64>,
    pub sock_bytes: Option<u64>,
    pub pgfault: Option<u64>,
    pub pgmajfault: Option<u64>,
    pub workingset_refault_anon: Option<u64>,
    pub workingset_refault_file: Option<u64>,
}

/// Selected counters from cgroup v2 `memory.events` / `memory.events.local`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupMemoryEvents {
    pub low: u64,
    pub high: u64,
    pub max: u64,
    pub oom: u64,
    pub oom_kill: u64,
    pub oom_group_kill: u64,
}

/// Cgroup v2 memory accounting snapshot.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CgroupMemorySnapshot {
    pub cgroup_path: String,
    pub memory_current_bytes: Option<u64>,
    pub memory_peak_bytes: Option<u64>,
    pub memory_swap_current_bytes: Option<u64>,
    pub memory_swap_peak_bytes: Option<u64>,
    pub memory_low: Option<CgroupLimit>,
    pub memory_high: Option<CgroupLimit>,
    pub memory_max: Option<CgroupLimit>,
    pub memory_swap_max: Option<CgroupLimit>,
    pub stat: Option<CgroupMemoryStat>,
    pub events: Option<CgroupMemoryEvents>,
    pub events_local: Option<CgroupMemoryEvents>,
    pub pressure: Option<PsiMemorySnapshot>,
}

/// Per-region DRM memory statistics in bytes (kept distinct per §7.2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrmRegionMemory {
    pub total_bytes: u64,
    pub shared_bytes: u64,
    pub resident_bytes: u64,
    pub active_bytes: u64,
    pub purgeable_bytes: u64,
    /// True if any value came from deprecated `drm-memory-*` keys instead of
    /// modern `drm-total-*` / `drm-resident-*` keys.
    pub used_deprecated_alias: bool,
}

impl DrmRegionMemory {
    pub fn saturating_add(&mut self, other: &Self) {
        self.total_bytes = self.total_bytes.saturating_add(other.total_bytes);
        self.shared_bytes = self.shared_bytes.saturating_add(other.shared_bytes);
        self.resident_bytes = self.resident_bytes.saturating_add(other.resident_bytes);
        self.active_bytes = self.active_bytes.saturating_add(other.active_bytes);
        self.purgeable_bytes = self.purgeable_bytes.saturating_add(other.purgeable_bytes);
        self.used_deprecated_alias |= other.used_deprecated_alias;
    }
}

/// Parsed single `/proc/<pid>/fdinfo/<fd>` DRM record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedDrmFdInfo {
    pub driver: Option<String>,
    pub pdev: Option<String>,
    pub client_id: Option<String>,
    pub regions: BTreeMap<String, DrmRegionMemory>,
}

/// Deduplicated DRM client record in a process-tree snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrmClientRecord {
    pub driver: String,
    pub pdev: Option<String>,
    pub client_id: Option<String>,
    pub unresolved_identity: bool,
    pub first_seen_pid: u32,
    pub duplicate_fd_count: u32,
    pub regions: BTreeMap<String, DrmRegionMemory>,
}

/// Aggregated DRM GPU fdinfo telemetry across a process tree (deduplicated).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrmGpuSnapshot {
    pub fds_scanned: u32,
    pub drm_fds_found: u32,
    pub duplicate_drm_fds_skipped: u32,
    pub unresolved_identity_fds: u32,
    pub unreadable_fdinfo_dirs: u32,
    /// Aggregated memory keyed by `driver:region` (e.g. `aurora:system`).
    pub totals_by_driver_region: BTreeMap<String, DrmRegionMemory>,
    /// Total across all drivers and regions (parallel metric; never add to PSS).
    pub total_all_regions: DrmRegionMemory,
    pub clients: Vec<DrmClientRecord>,
}

impl DrmGpuSnapshot {
    pub fn resident_mib(&self) -> f64 {
        bytes_to_mib(self.total_all_regions.resident_bytes)
    }

    pub fn total_mib(&self) -> f64 {
        bytes_to_mib(self.total_all_regions.total_bytes)
    }
}

/// Parsed `/sys/block/zram*/mm_stat` device metrics.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ZramDeviceStat {
    pub device: String,
    pub comp_algorithm: Option<String>,
    pub orig_data_size_bytes: u64,
    pub compr_data_size_bytes: u64,
    pub mem_used_total_bytes: u64,
    pub mem_limit_bytes: u64,
    pub mem_used_max_bytes: u64,
    pub same_pages: u64,
    pub pages_compacted: u64,
    pub huge_pages: Option<u64>,
    pub huge_pages_since: Option<u64>,
    /// `orig_data_size / compr_data_size` (payload compression ratio).
    pub payload_compression_ratio: Option<f64>,
    /// `orig_data_size / mem_used_total` (effective ratio including zsmalloc overhead).
    pub effective_compression_ratio: Option<f64>,
}

/// Host memory summary parsed from `/proc/meminfo` (all sizes in KiB).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostMemorySnapshot {
    pub mem_total_kib: u64,
    pub mem_free_kib: u64,
    pub mem_available_kib: u64,
    pub buffers_kib: u64,
    pub cached_kib: u64,
    pub shmem_kib: u64,
    pub swap_total_kib: u64,
    pub swap_free_kib: u64,
    pub available_ratio: f64,
}

/// Complete parallel Linux RAM telemetry snapshot without double-counting.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RamTelemetrySnapshot {
    pub timestamp_unix_ms: u64,
    pub page_size_bytes: u64,
    pub process_tree: ProcessTreeSnapshot,
    pub cgroup: Option<CgroupMemorySnapshot>,
    pub cgroup_unavailable_reason: Option<String>,
    pub drm_gpu: DrmGpuSnapshot,
    pub zram: Vec<ZramDeviceStat>,
    pub host_memory: Option<HostMemorySnapshot>,
    pub host_psi: Option<PsiMemorySnapshot>,
}

/// Paired delta between two [`RamTelemetrySnapshot`] readings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetryDelta {
    pub pss_delta_kib: i64,
    pub pss_anon_delta_kib: i64,
    pub pss_file_delta_kib: i64,
    pub pss_shmem_delta_kib: i64,
    pub private_dirty_delta_kib: i64,
    pub swap_pss_delta_kib: i64,
    pub rss_delta_kib: i64,
    pub drm_resident_delta_bytes: i64,
    pub drm_total_delta_bytes: i64,
    pub cgroup_current_delta_bytes: Option<i64>,
    pub cgroup_swap_delta_bytes: Option<i64>,
    pub host_psi_some_delta_us: Option<i64>,
    pub host_psi_full_delta_us: Option<i64>,
    pub zram_orig_delta_bytes: Option<i64>,
    pub zram_compr_delta_bytes: Option<i64>,
    pub zram_mem_used_delta_bytes: Option<i64>,
}

impl TelemetryDelta {
    pub fn between(before: &RamTelemetrySnapshot, after: &RamTelemetrySnapshot) -> Self {
        let diff_u64 = |a: u64, b: u64| -> i64 { (b as i128 - a as i128) as i64 };
        let zram_sum = |zs: &[ZramDeviceStat]| -> Option<(u64, u64, u64)> {
            if zs.is_empty() {
                return None;
            }
            Some(zs.iter().fold((0u64, 0u64, 0u64), |acc, z| {
                (
                    acc.0.saturating_add(z.orig_data_size_bytes),
                    acc.1.saturating_add(z.compr_data_size_bytes),
                    acc.2.saturating_add(z.mem_used_total_bytes),
                )
            }))
        };
        let (zram_orig, zram_compr, zram_mem) =
            match (zram_sum(&before.zram), zram_sum(&after.zram)) {
                (Some(b), Some(a)) => (
                    Some(diff_u64(b.0, a.0)),
                    Some(diff_u64(b.1, a.1)),
                    Some(diff_u64(b.2, a.2)),
                ),
                _ => (None, None, None),
            };
        Self {
            pss_delta_kib: diff_u64(
                before.process_tree.totals.pss_kib,
                after.process_tree.totals.pss_kib,
            ),
            pss_anon_delta_kib: diff_u64(
                before.process_tree.totals.pss_anon_kib,
                after.process_tree.totals.pss_anon_kib,
            ),
            pss_file_delta_kib: diff_u64(
                before.process_tree.totals.pss_file_kib,
                after.process_tree.totals.pss_file_kib,
            ),
            pss_shmem_delta_kib: diff_u64(
                before.process_tree.totals.pss_shmem_kib,
                after.process_tree.totals.pss_shmem_kib,
            ),
            private_dirty_delta_kib: diff_u64(
                before.process_tree.totals.private_dirty_kib,
                after.process_tree.totals.private_dirty_kib,
            ),
            swap_pss_delta_kib: diff_u64(
                before.process_tree.totals.swap_pss_kib,
                after.process_tree.totals.swap_pss_kib,
            ),
            rss_delta_kib: diff_u64(
                before.process_tree.totals.rss_kib,
                after.process_tree.totals.rss_kib,
            ),
            drm_resident_delta_bytes: diff_u64(
                before.drm_gpu.total_all_regions.resident_bytes,
                after.drm_gpu.total_all_regions.resident_bytes,
            ),
            drm_total_delta_bytes: diff_u64(
                before.drm_gpu.total_all_regions.total_bytes,
                after.drm_gpu.total_all_regions.total_bytes,
            ),
            cgroup_current_delta_bytes: before
                .cgroup
                .as_ref()
                .and_then(|c| c.memory_current_bytes)
                .zip(after.cgroup.as_ref().and_then(|c| c.memory_current_bytes))
                .map(|(b, a)| diff_u64(b, a)),
            cgroup_swap_delta_bytes: before
                .cgroup
                .as_ref()
                .and_then(|c| c.memory_swap_current_bytes)
                .zip(
                    after
                        .cgroup
                        .as_ref()
                        .and_then(|c| c.memory_swap_current_bytes),
                )
                .map(|(b, a)| diff_u64(b, a)),
            host_psi_some_delta_us: before
                .host_psi
                .and_then(|p| p.some)
                .zip(after.host_psi.and_then(|p| p.some))
                .map(|(b, a)| diff_u64(b.total_us, a.total_us)),
            host_psi_full_delta_us: before
                .host_psi
                .and_then(|p| p.full)
                .zip(after.host_psi.and_then(|p| p.full))
                .map(|(b, a)| diff_u64(b.total_us, a.total_us)),
            zram_orig_delta_bytes: zram_orig,
            zram_compr_delta_bytes: zram_compr,
            zram_mem_used_delta_bytes: zram_mem,
        }
    }
}

/// CPU usage measurement over an elapsed interval for a process tree.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CpuUsageSample {
    pub elapsed_ms: u64,
    pub cpu_percent: f64,
    pub total_delta_ticks: u64,
    pub clk_tck: u64,
}

/// Convert KiB to MiB (`kib / 1024.0`).
pub fn kib_to_mib(kib: u64) -> f64 {
    kib as f64 / 1024.0
}

/// Convert bytes to MiB (`bytes / 1_048_576.0`).
pub fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Query the runtime OS page size in bytes (`sysconf(_SC_PAGESIZE)`).
pub fn page_size_bytes() -> u64 {
    #[cfg(unix)]
    {
        let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if sz > 0 { sz as u64 } else { 4096 }
    }
    #[cfg(not(unix))]
    {
        4096
    }
}

/// Query kernel clock ticks per second (`sysconf(_SC_CLK_TCK)`).
pub fn clk_tck() -> u64 {
    #[cfg(unix)]
    {
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz > 0 { hz as u64 } else { 100 }
    }
    #[cfg(not(unix))]
    {
        100
    }
}

fn unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Parse `/proc/<pid>/smaps_rollup` text into a [`SmapsRollup`].
pub fn parse_smaps_rollup(content: &str) -> SmapsRollup {
    let mut out = SmapsRollup::default();
    for line in content.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let Some(num_token) = rest.split_ascii_whitespace().next() else {
            continue;
        };
        let Ok(val_kib) = num_token.parse::<u64>() else {
            continue;
        };
        match key.trim() {
            "Rss" => out.rss_kib = val_kib,
            "Pss" => out.pss_kib = val_kib,
            "Pss_Dirty" => out.pss_dirty_kib = val_kib,
            "Pss_Anon" => out.pss_anon_kib = val_kib,
            "Pss_File" => out.pss_file_kib = val_kib,
            "Pss_Shmem" => out.pss_shmem_kib = val_kib,
            "Shared_Clean" => out.shared_clean_kib = val_kib,
            "Shared_Dirty" => out.shared_dirty_kib = val_kib,
            "Private_Clean" => out.private_clean_kib = val_kib,
            "Private_Dirty" => out.private_dirty_kib = val_kib,
            "Referenced" => out.referenced_kib = val_kib,
            "Anonymous" => out.anonymous_kib = val_kib,
            "Swap" => out.swap_kib = val_kib,
            "SwapPss" => out.swap_pss_kib = val_kib,
            "Locked" => out.locked_kib = val_kib,
            _ => {}
        }
    }
    out
}

/// Parse `/proc/<pid>/stat` safely even when `comm` contains spaces or nested parentheses.
pub fn parse_proc_stat(content: &str) -> Option<ProcStat> {
    let trimmed = content.trim();
    let open = trimmed.find('(')?;
    let close = trimmed.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid: u32 = trimmed[..open].trim().parse().ok()?;
    let comm = trimmed[open + 1..close].to_owned();
    // Fields after `)` begin at field 3 (`state`).
    // Index mapping in `rest`:
    //   0 -> field 3 (state)
    //   1 -> field 4 (ppid)
    //  11 -> field 14 (utime)
    //  12 -> field 15 (stime)
    //  19 -> field 22 (starttime)
    let rest: Vec<&str> = trimmed[close + 1..].split_ascii_whitespace().collect();
    if rest.len() <= 19 {
        return None;
    }
    let ppid = rest[1].parse::<i32>().ok()?;
    let utime_ticks = rest[11].parse::<u64>().ok()?;
    let stime_ticks = rest[12].parse::<u64>().ok()?;
    let starttime_ticks = rest[19].parse::<u64>().ok()?;
    Some(ProcStat {
        pid,
        comm,
        ppid,
        utime_ticks,
        stime_ticks,
        starttime_ticks,
    })
}

/// Parse `/proc/pressure/memory` or cgroup v2 `memory.pressure`.
pub fn parse_psi_memory(content: &str) -> PsiMemorySnapshot {
    let mut out = PsiMemorySnapshot::default();
    for line in content.lines() {
        let mut tokens = line.split_ascii_whitespace();
        let Some(kind) = tokens.next() else {
            continue;
        };
        if kind != "some" && kind != "full" {
            continue;
        }
        let mut parsed = PsiLine::default();
        let mut saw_any = false;
        for token in tokens {
            let Some((k, v)) = token.split_once('=') else {
                continue;
            };
            match k {
                "avg10" => {
                    if let Ok(x) = v.parse::<f64>() {
                        parsed.avg10 = x;
                        saw_any = true;
                    }
                }
                "avg60" => {
                    if let Ok(x) = v.parse::<f64>() {
                        parsed.avg60 = x;
                        saw_any = true;
                    }
                }
                "avg300" => {
                    if let Ok(x) = v.parse::<f64>() {
                        parsed.avg300 = x;
                        saw_any = true;
                    }
                }
                "total" => {
                    if let Ok(x) = v.parse::<u64>() {
                        parsed.total_us = x;
                        saw_any = true;
                    }
                }
                _ => {}
            }
        }
        if saw_any {
            if kind == "some" {
                out.some = Some(parsed);
            } else {
                out.full = Some(parsed);
            }
        }
    }
    out
}

/// Extract the unified cgroup v2 relative path (`0::<path>`) from `/proc/<pid>/cgroup`.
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
pub fn parse_cgroup_limit(content: &str) -> Option<CgroupLimit> {
    let trimmed = content.trim();
    if trimmed == "max" {
        Some(CgroupLimit::Max)
    } else {
        trimmed.parse::<u64>().ok().map(CgroupLimit::Bytes)
    }
}

/// Parse cgroup v2 `memory.stat` key-value lines.
pub fn parse_cgroup_memory_stat(content: &str) -> CgroupMemoryStat {
    let mut out = CgroupMemoryStat::default();
    for line in content.lines() {
        let mut parts = line.split_ascii_whitespace();
        let (Some(k), Some(v)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(n) = v.parse::<u64>() else {
            continue;
        };
        match k {
            "anon" => out.anon_bytes = Some(n),
            "file" => out.file_bytes = Some(n),
            "shmem" => out.shmem_bytes = Some(n),
            "kernel" => out.kernel_bytes = Some(n),
            "slab" => out.slab_bytes = Some(n),
            "sock" => out.sock_bytes = Some(n),
            "pgfault" => out.pgfault = Some(n),
            "pgmajfault" => out.pgmajfault = Some(n),
            "workingset_refault_anon" => out.workingset_refault_anon = Some(n),
            "workingset_refault_file" => out.workingset_refault_file = Some(n),
            _ => {}
        }
    }
    out
}

/// Parse cgroup v2 `memory.events` or `memory.events.local`.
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

/// Parse a DRM memory byte value supporting bare bytes (e.g. Asahi `aurora`)
/// as well as `B`, `KiB`, `MiB`, `GiB`, `kB`, `MB`, `GB`.
pub fn parse_drm_size_bytes(raw: &str) -> Option<u64> {
    let mut parts = raw.split_ascii_whitespace();
    let num = parts.next()?.parse::<u64>().ok()?;
    let unit = parts.next();
    let mult: u64 = match unit {
        None => 1,
        Some(u) => match u.to_ascii_lowercase().as_str() {
            "b" | "bytes" => 1,
            "kib" | "kb" => 1024,
            "mib" | "mb" => 1024 * 1024,
            "gib" | "gb" => 1024 * 1024 * 1024,
            _ => return None,
        },
    };
    num.checked_mul(mult)
}

/// Parse a single `/proc/<pid>/fdinfo/<fd>` payload for DRM usage stats.
///
/// Returns `None` if the fdinfo does not look like a DRM client descriptor.
/// Never double-counts deprecated `drm-memory-<region>` aliases when modern
/// `drm-total-<region>` or `drm-resident-<region>` keys are present for the
/// same region.
pub fn parse_drm_fdinfo(content: &str) -> Option<ParsedDrmFdInfo> {
    let mut info = ParsedDrmFdInfo::default();
    let mut is_drm = false;
    let mut deprecated_memory: BTreeMap<String, u64> = BTreeMap::new();
    let mut saw_modern_total: HashSet<String> = HashSet::new();
    let mut saw_modern_resident: HashSet<String> = HashSet::new();

    for line in content.lines() {
        let Some((key_raw, val_raw)) = line.split_once(':') else {
            continue;
        };
        let key = key_raw.trim();
        let val = val_raw.trim();
        if key == "drm-driver" {
            is_drm = true;
            if !val.is_empty() {
                info.driver = Some(val.to_owned());
            }
        } else if key == "drm-pdev" {
            is_drm = true;
            if !val.is_empty() {
                info.pdev = Some(val.to_owned());
            }
        } else if key == "drm-client-id" {
            is_drm = true;
            if !val.is_empty() {
                info.client_id = Some(val.to_owned());
            }
        } else if let Some(region) = key.strip_prefix("drm-total-") {
            if let Some(bytes) = parse_drm_size_bytes(val) {
                is_drm = true;
                saw_modern_total.insert(region.to_owned());
                info.regions
                    .entry(region.to_owned())
                    .or_default()
                    .total_bytes = bytes;
            }
        } else if let Some(region) = key.strip_prefix("drm-shared-") {
            if let Some(bytes) = parse_drm_size_bytes(val) {
                is_drm = true;
                info.regions
                    .entry(region.to_owned())
                    .or_default()
                    .shared_bytes = bytes;
            }
        } else if let Some(region) = key.strip_prefix("drm-resident-") {
            if let Some(bytes) = parse_drm_size_bytes(val) {
                is_drm = true;
                saw_modern_resident.insert(region.to_owned());
                info.regions
                    .entry(region.to_owned())
                    .or_default()
                    .resident_bytes = bytes;
            }
        } else if let Some(region) = key.strip_prefix("drm-active-") {
            if let Some(bytes) = parse_drm_size_bytes(val) {
                is_drm = true;
                info.regions
                    .entry(region.to_owned())
                    .or_default()
                    .active_bytes = bytes;
            }
        } else if let Some(region) = key.strip_prefix("drm-purgeable-") {
            if let Some(bytes) = parse_drm_size_bytes(val) {
                is_drm = true;
                info.regions
                    .entry(region.to_owned())
                    .or_default()
                    .purgeable_bytes = bytes;
            }
        } else if let Some(region) = key.strip_prefix("drm-memory-")
            && let Some(bytes) = parse_drm_size_bytes(val)
        {
            is_drm = true;
            deprecated_memory.insert(region.to_owned(), bytes);
        }
    }

    if !is_drm {
        return None;
    }

    // Apply deprecated `drm-memory-<region>` ONLY when modern `drm-total-<region>`
    // and `drm-resident-<region>` were both absent for that region.
    for (region, bytes) in deprecated_memory {
        if !saw_modern_total.contains(&region) && !saw_modern_resident.contains(&region) {
            let entry = info.regions.entry(region).or_default();
            entry.resident_bytes = bytes;
            entry.used_deprecated_alias = true;
        }
    }

    Some(info)
}

/// Deduplicate raw per-(pid, fd) DRM records into a [`DrmGpuSnapshot`].
///
/// Handles sharing `(driver, pdev, client_id)` are counted once per sample.
/// Handles lacking `client_id` are flagged via `unresolved_identity_fds` and
/// retained per `(pid, fd)` so nothing is silently dropped.
pub fn aggregate_drm_fdinfo(
    raw_records: &[(u32, u32, ParsedDrmFdInfo)],
    fds_scanned: u32,
    unreadable_fdinfo_dirs: u32,
) -> DrmGpuSnapshot {
    let mut snap = DrmGpuSnapshot {
        fds_scanned,
        drm_fds_found: raw_records.len() as u32,
        unreadable_fdinfo_dirs,
        ..Default::default()
    };

    #[derive(Hash, PartialEq, Eq)]
    enum ClientKey {
        Resolved {
            driver: String,
            pdev: Option<String>,
            client_id: String,
        },
        Unresolved {
            pid: u32,
            fd: u32,
        },
    }

    let mut seen: HashMap<ClientKey, usize> = HashMap::new();
    for (pid, fd, parsed) in raw_records {
        let driver = parsed
            .driver
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        let (key, unresolved) = match &parsed.client_id {
            Some(cid) => (
                ClientKey::Resolved {
                    driver: driver.clone(),
                    pdev: parsed.pdev.clone(),
                    client_id: cid.clone(),
                },
                false,
            ),
            None => {
                snap.unresolved_identity_fds = snap.unresolved_identity_fds.saturating_add(1);
                (ClientKey::Unresolved { pid: *pid, fd: *fd }, true)
            }
        };

        if let Some(&idx) = seen.get(&key) {
            snap.duplicate_drm_fds_skipped = snap.duplicate_drm_fds_skipped.saturating_add(1);
            snap.clients[idx].duplicate_fd_count =
                snap.clients[idx].duplicate_fd_count.saturating_add(1);
            continue;
        }

        let idx = snap.clients.len();
        seen.insert(key, idx);
        for (region, mem) in &parsed.regions {
            let bucket = format!("{driver}:{region}");
            snap.totals_by_driver_region
                .entry(bucket)
                .or_default()
                .saturating_add(mem);
            snap.total_all_regions.saturating_add(mem);
        }
        snap.clients.push(DrmClientRecord {
            driver,
            pdev: parsed.pdev.clone(),
            client_id: parsed.client_id.clone(),
            unresolved_identity: unresolved,
            first_seen_pid: *pid,
            duplicate_fd_count: 1,
            regions: parsed.regions.clone(),
        });
    }

    snap
}

/// Parse active compression algorithm from `/sys/block/zram*/comp_algorithm` (e.g. `[lzo-rle] lzo zstd`).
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

/// Parse `/sys/block/zram*/mm_stat` (7-9 whitespace-separated columns).
pub fn parse_zram_mm_stat(
    device: &str,
    content: &str,
    comp_algorithm: Option<String>,
) -> Option<ZramDeviceStat> {
    let nums: Vec<u64> = content
        .split_ascii_whitespace()
        .map(|t| t.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    if nums.len() < 7 {
        return None;
    }
    let orig = nums[0];
    let compr = nums[1];
    let mem_used = nums[2];
    let payload_ratio = (compr > 0).then(|| orig as f64 / compr as f64);
    let effective_ratio = (mem_used > 0).then(|| orig as f64 / mem_used as f64);
    Some(ZramDeviceStat {
        device: device.to_owned(),
        comp_algorithm,
        orig_data_size_bytes: orig,
        compr_data_size_bytes: compr,
        mem_used_total_bytes: mem_used,
        mem_limit_bytes: nums[3],
        mem_used_max_bytes: nums[4],
        same_pages: nums[5],
        pages_compacted: nums[6],
        huge_pages: nums.get(7).copied(),
        huge_pages_since: nums.get(8).copied(),
        payload_compression_ratio: payload_ratio,
        effective_compression_ratio: effective_ratio,
    })
}

/// Parse `/proc/meminfo` for host headroom and swap totals.
pub fn parse_meminfo(content: &str) -> Option<HostMemorySnapshot> {
    let mut out = HostMemorySnapshot::default();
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
    out.available_ratio = out.mem_available_kib as f64 / out.mem_total_kib as f64;
    Some(out)
}

/// Classify a Chromium/CEF process role using its cmdline arguments and thread names.
///
/// On CEF 158 Linux, renderers, the GPU process, and zygote-forked utilities
/// retain `--type=zygote` in `/proc/<pid>/cmdline`; inspecting thread names
/// (`VizCompositorTh`/`GpuWatchdog`/`CrGpuMain` for GPU, `Compositor` for
/// renderers, and `Chrome_ChildIOT` for zygote-forked utilities) separates
/// live children from idle zygotes.
pub fn classify_process_role(
    is_root: bool,
    cmdline_args: &[String],
    thread_comms: &[String],
) -> (ProcessRole, Option<String>) {
    if is_root {
        return (ProcessRole::Browser, None);
    }
    let mut proc_type: Option<&str> = None;
    let mut utility_sub_type: Option<String> = None;
    for arg in cmdline_args {
        if let Some(t) = arg.strip_prefix("--type=") {
            proc_type = Some(t);
        } else if let Some(st) = arg.strip_prefix("--utility-sub-type=") {
            utility_sub_type = Some(st.to_owned());
        }
    }
    let has_gpu_thread = thread_comms
        .iter()
        .any(|c| matches!(c.as_str(), "VizCompositorTh" | "GpuWatchdog" | "CrGpuMain"));
    let has_compositor_thread = thread_comms.iter().any(|c| c == "Compositor");
    let has_v8_thread = thread_comms
        .iter()
        .any(|c| c.starts_with("V8 DefaultWorke") || c == "BlinkTestRunner");
    let has_child_io_thread = thread_comms
        .iter()
        .any(|c| c == "Chrome_ChildIOT" || c == "Chrome_ChildIOThread");
    match proc_type {
        Some("renderer") => (ProcessRole::Renderer, None),
        Some("gpu-process") => (ProcessRole::Gpu, None),
        Some("utility") => (ProcessRole::Utility, utility_sub_type),
        Some("zygote") => {
            if has_gpu_thread {
                (ProcessRole::Gpu, None)
            } else if has_compositor_thread || has_v8_thread {
                (ProcessRole::Renderer, None)
            } else if has_child_io_thread {
                (ProcessRole::Utility, utility_sub_type)
            } else {
                (ProcessRole::Zygote, None)
            }
        }
        _ => {
            if has_gpu_thread {
                (ProcessRole::Gpu, None)
            } else if has_compositor_thread {
                (ProcessRole::Renderer, None)
            } else {
                (ProcessRole::Other, utility_sub_type)
            }
        }
    }
}

fn read_cmdline_args(proc_dir: &Path) -> Vec<String> {
    let Ok(bytes) = fs::read(proc_dir.join("cmdline")) else {
        return Vec::new();
    };
    bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

fn read_thread_comms(proc_dir: &Path) -> Vec<String> {
    let mut comms = Vec::new();
    let Ok(entries) = fs::read_dir(proc_dir.join("task")) else {
        return comms;
    };
    for entry in entries.flatten() {
        if let Ok(comm) = fs::read_to_string(entry.path().join("comm")) {
            comms.push(comm.trim().to_owned());
        }
    }
    comms
}

fn read_ns_link(proc_dir: &Path, ns: &str) -> Option<PathBuf> {
    fs::read_link(proc_dir.join("ns").join(ns)).ok()
}

fn read_sandbox_status(proc_dir: &Path, root_proc_dir: &Path) -> SandboxStatus {
    let mut status = SandboxStatus::default();
    if let Ok(text) = fs::read_to_string(proc_dir.join("status")) {
        for line in text.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let val = v.trim();
            match k.trim() {
                "NoNewPrivs" => status.no_new_privs = Some(val == "1"),
                "Seccomp" => status.seccomp_mode = val.parse::<u32>().ok(),
                "Seccomp_filters" => status.seccomp_filters = val.parse::<u32>().ok(),
                "CapEff" => {
                    status.cap_eff_zero = u64::from_str_radix(val, 16).ok().map(|bits| bits == 0);
                }
                _ => {}
            }
        }
    }
    let cmp_ns = |name: &str| -> Option<bool> {
        let a = read_ns_link(proc_dir, name)?;
        let b = read_ns_link(root_proc_dir, name)?;
        Some(a != b)
    };
    status.isolated_pid_ns = cmp_ns("pid");
    status.isolated_user_ns = cmp_ns("user");
    status.isolated_net_ns = cmp_ns("net");
    status
}

/// Enumerate `root_pid` and all descendant PIDs via `/proc/<pid>/task/*/children`.
pub fn enumerate_process_tree_pids(root_pid: u32) -> Vec<u32> {
    let mut visited = BTreeSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        let task_dir = PathBuf::from(format!("/proc/{pid}/task"));
        let Ok(entries) = fs::read_dir(task_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let children_path = entry.path().join("children");
            let Ok(text) = fs::read_to_string(children_path) else {
                continue;
            };
            for tok in text.split_ascii_whitespace() {
                if let Ok(child_pid) = tok.parse::<u32>()
                    && !visited.contains(&child_pid)
                {
                    stack.push(child_pid);
                }
            }
        }
    }
    visited.into_iter().collect()
}

/// Collect a deduplicated [`ProcessTreeSnapshot`] rooted at `root_pid`.
pub fn collect_process_tree(root_pid: u32) -> ProcessTreeSnapshot {
    let pids = enumerate_process_tree_pids(root_pid);
    collect_process_set(root_pid, &pids)
}

/// Collect a deduplicated [`ProcessTreeSnapshot`] over an explicit set of PIDs.
pub fn collect_process_set(root_pid: u32, pids: &[u32]) -> ProcessTreeSnapshot {
    let root_proc = PathBuf::from(format!("/proc/{root_pid}"));
    let mut snap = ProcessTreeSnapshot {
        root_pid,
        total_processes_discovered: pids.len() as u32,
        ..Default::default()
    };
    let mut seen_identities: HashSet<(u32, u64)> = HashSet::new();
    let mut cgroup_paths: BTreeSet<String> = BTreeSet::new();

    for &pid in pids {
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        let stat_before = fs::read_to_string(proc_dir.join("stat"))
            .ok()
            .and_then(|s| parse_proc_stat(&s));
        let Some(stat_before) = stat_before else {
            snap.unreadable_or_exited_pids.push(pid);
            continue;
        };
        let smaps_text = match fs::read_to_string(proc_dir.join("smaps_rollup")) {
            Ok(text) => text,
            Err(_) => {
                snap.unreadable_or_exited_pids.push(pid);
                continue;
            }
        };
        // Re-check starttime after reading smaps_rollup to reject PID reuse races.
        let stat_after = fs::read_to_string(proc_dir.join("stat"))
            .ok()
            .and_then(|s| parse_proc_stat(&s));
        let Some(stat_after) = stat_after else {
            snap.unreadable_or_exited_pids.push(pid);
            continue;
        };
        if stat_after.starttime_ticks != stat_before.starttime_ticks {
            snap.unreadable_or_exited_pids.push(pid);
            continue;
        }
        if !seen_identities.insert((pid, stat_after.starttime_ticks)) {
            continue;
        }

        let smaps = parse_smaps_rollup(&smaps_text);
        let cmdline_args = read_cmdline_args(&proc_dir);
        let thread_comms = read_thread_comms(&proc_dir);
        let (role, utility_sub_type) =
            classify_process_role(pid == root_pid, &cmdline_args, &thread_comms);
        let open_fds = fs::read_dir(proc_dir.join("fd"))
            .ok()
            .map(|iter| iter.count() as u32);
        let sandbox = read_sandbox_status(&proc_dir, &root_proc);
        if let Ok(cg_text) = fs::read_to_string(proc_dir.join("cgroup"))
            && let Some(cg_path) = parse_cgroup_v2_path(&cg_text)
        {
            cgroup_paths.insert(cg_path);
        }

        snap.totals.saturating_add(&smaps);
        let role_summary = snap.by_role.entry(role).or_default();
        role_summary.count = role_summary.count.saturating_add(1);
        role_summary.smaps.saturating_add(&smaps);

        snap.readable_processes = snap.readable_processes.saturating_add(1);
        snap.processes.push(ProcessMemoryEntry {
            pid,
            ppid: stat_after.ppid,
            starttime_ticks: stat_after.starttime_ticks,
            comm: stat_after.comm,
            role,
            utility_sub_type,
            smaps,
            cpu_ticks: stat_after
                .utime_ticks
                .saturating_add(stat_after.stime_ticks),
            thread_count: thread_comms.len() as u32,
            open_fds,
            sandbox,
        });
    }

    snap.distinct_cgroups = cgroup_paths.into_iter().collect();
    snap.all_in_single_cgroup = snap.distinct_cgroups.len() == 1;
    snap
}

/// Collect deduplicated DRM GPU fdinfo memory across the given PIDs.
pub fn collect_drm_gpu(pids: &[u32]) -> DrmGpuSnapshot {
    let mut raw_records = Vec::new();
    let mut fds_scanned = 0u32;
    let mut unreadable_dirs = 0u32;

    for &pid in pids {
        let fdinfo_dir = PathBuf::from(format!("/proc/{pid}/fdinfo"));
        let Ok(entries) = fs::read_dir(&fdinfo_dir) else {
            unreadable_dirs = unreadable_dirs.saturating_add(1);
            continue;
        };
        for entry in entries.flatten() {
            let Ok(fd_num) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            fds_scanned = fds_scanned.saturating_add(1);
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            if let Some(parsed) = parse_drm_fdinfo(&text) {
                raw_records.push((pid, fd_num, parsed));
            }
        }
    }

    aggregate_drm_fdinfo(&raw_records, fds_scanned, unreadable_dirs)
}

/// Resolve the cgroup v2 directory for `pid` under `/sys/fs/cgroup`.
pub fn resolve_pid_cgroup_dir(pid: u32) -> Result<PathBuf, String> {
    let content = fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .map_err(|e| format!("cannot read /proc/{pid}/cgroup: {e}"))?;
    let rel = parse_cgroup_v2_path(&content)
        .ok_or_else(|| format!("no unified cgroup v2 entry in /proc/{pid}/cgroup"))?;
    let trimmed = rel.trim_start_matches('/');
    let dir = if trimmed.is_empty() {
        PathBuf::from("/sys/fs/cgroup")
    } else {
        PathBuf::from("/sys/fs/cgroup").join(trimmed)
    };
    if dir.is_dir() {
        Ok(dir)
    } else {
        Err(format!("cgroup directory not found: {}", dir.display()))
    }
}

/// Collect cgroup v2 memory files from `cgroup_dir`.
pub fn collect_cgroup_memory(cgroup_dir: &Path) -> Result<CgroupMemorySnapshot, String> {
    if !cgroup_dir.is_dir() {
        return Err(format!(
            "cgroup directory does not exist: {}",
            cgroup_dir.display()
        ));
    }
    let read_u64 = |name: &str| -> Option<u64> {
        fs::read_to_string(cgroup_dir.join(name))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    let read_limit = |name: &str| -> Option<CgroupLimit> {
        let s = fs::read_to_string(cgroup_dir.join(name)).ok()?;
        parse_cgroup_limit(&s)
    };
    let stat = fs::read_to_string(cgroup_dir.join("memory.stat"))
        .ok()
        .map(|s| parse_cgroup_memory_stat(&s));
    let events = fs::read_to_string(cgroup_dir.join("memory.events"))
        .ok()
        .map(|s| parse_cgroup_memory_events(&s));
    let events_local = fs::read_to_string(cgroup_dir.join("memory.events.local"))
        .ok()
        .map(|s| parse_cgroup_memory_events(&s));
    let pressure = fs::read_to_string(cgroup_dir.join("memory.pressure"))
        .ok()
        .map(|s| parse_psi_memory(&s));

    Ok(CgroupMemorySnapshot {
        cgroup_path: cgroup_dir.display().to_string(),
        memory_current_bytes: read_u64("memory.current"),
        memory_peak_bytes: read_u64("memory.peak"),
        memory_swap_current_bytes: read_u64("memory.swap.current"),
        memory_swap_peak_bytes: read_u64("memory.swap.peak"),
        memory_low: read_limit("memory.low"),
        memory_high: read_limit("memory.high"),
        memory_max: read_limit("memory.max"),
        memory_swap_max: read_limit("memory.swap.max"),
        stat,
        events,
        events_local,
        pressure,
    })
}

/// Collect all `/sys/block/zram*/mm_stat` entries on the host.
pub fn collect_zram_stats() -> Vec<ZramDeviceStat> {
    let mut devices = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/block") else {
        return devices;
    };
    let mut names: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("zram"))
        .collect();
    names.sort();

    for name in names {
        let base = PathBuf::from("/sys/block").join(&name);
        let Ok(mm_stat) = fs::read_to_string(base.join("mm_stat")) else {
            continue;
        };
        let comp = fs::read_to_string(base.join("comp_algorithm"))
            .ok()
            .and_then(|s| parse_zram_comp_algorithm(&s));
        if let Some(parsed) = parse_zram_mm_stat(&name, &mm_stat, comp) {
            devices.push(parsed);
        }
    }
    devices
}

/// Collect host memory stats from `/proc/meminfo`.
pub fn collect_host_memory() -> Option<HostMemorySnapshot> {
    let content = fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo(&content)
}

/// Collect global memory PSI from `/proc/pressure/memory`.
pub fn collect_host_psi() -> Option<PsiMemorySnapshot> {
    let content = fs::read_to_string("/proc/pressure/memory").ok()?;
    let parsed = parse_psi_memory(&content);
    (parsed.some.is_some() || parsed.full.is_some()).then_some(parsed)
}

/// Collect a complete parallel telemetry snapshot for `root_pid`.
///
/// If `cgroup_override` is `Some(path)`, cgroup v2 stats are read from that
/// directory; otherwise the PID's own cgroup v2 directory is resolved from
/// `/proc/<root_pid>/cgroup`.
pub fn collect_snapshot(root_pid: u32, cgroup_override: Option<&Path>) -> RamTelemetrySnapshot {
    let pids = enumerate_process_tree_pids(root_pid);
    let process_tree = collect_process_set(root_pid, &pids);
    let drm_gpu = collect_drm_gpu(&pids);

    let (cgroup, cgroup_unavailable_reason) = match cgroup_override {
        Some(dir) => match collect_cgroup_memory(dir) {
            Ok(cg) => (Some(cg), None),
            Err(reason) => (None, Some(reason)),
        },
        None => {
            match resolve_pid_cgroup_dir(root_pid).and_then(|dir| collect_cgroup_memory(&dir)) {
                Ok(cg) => (Some(cg), None),
                Err(reason) => (None, Some(reason)),
            }
        }
    };

    RamTelemetrySnapshot {
        timestamp_unix_ms: unix_timestamp_ms(),
        page_size_bytes: page_size_bytes(),
        process_tree,
        cgroup,
        cgroup_unavailable_reason,
        drm_gpu,
        zram: collect_zram_stats(),
        host_memory: collect_host_memory(),
        host_psi: collect_host_psi(),
    }
}

/// Read total CPU ticks (`utime + stime`) across the process tree of `root_pid`.
pub fn sample_tree_cpu_ticks(root_pid: u32) -> HashMap<(u32, u64), u64> {
    let mut map = HashMap::new();
    for pid in enumerate_process_tree_pids(root_pid) {
        if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(st) = parse_proc_stat(&text)
        {
            map.insert(
                (pid, st.starttime_ticks),
                st.utime_ticks.saturating_add(st.stime_ticks),
            );
        }
    }
    map
}

/// Compute aggregate CPU usage (%) over a measurement window from two tick snapshots.
pub fn compute_cpu_usage(
    before: &HashMap<(u32, u64), u64>,
    after: &HashMap<(u32, u64), u64>,
    elapsed: Duration,
) -> CpuUsageSample {
    let hz = clk_tck();
    let mut delta_ticks = 0u64;
    for (id, &after_ticks) in after {
        let prev = before.get(id).copied().unwrap_or(0);
        delta_ticks = delta_ticks.saturating_add(after_ticks.saturating_sub(prev));
    }
    let secs = elapsed.as_secs_f64();
    let cpu_percent = if secs > 0.0 && hz > 0 {
        (delta_ticks as f64 / hz as f64 / secs) * 100.0
    } else {
        0.0
    };
    CpuUsageSample {
        elapsed_ms: elapsed.as_millis() as u64,
        cpu_percent,
        total_delta_ticks: delta_ticks,
        clk_tck: hz,
    }
}

/// Convenience helper for out-of-loop callers: sample CPU over `window`.
pub fn measure_tree_cpu_blocking(root_pid: u32, window: Duration) -> CpuUsageSample {
    let started = Instant::now();
    let before = sample_tree_cpu_ticks(root_pid);
    thread::sleep(window);
    let after = sample_tree_cpu_ticks(root_pid);
    compute_cpu_usage(&before, &after, started.elapsed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_asahi_smaps_rollup() {
        let sample = "\
aaab2fc80000-fffff2a14000 ---p 00000000 00:00 0                          [rollup]
Rss:               128400 kB
Pss:                94210 kB
Pss_Dirty:          41200 kB
Pss_Anon:           40128 kB
Pss_File:           52910 kB
Pss_Shmem:           1172 kB
Shared_Clean:       64000 kB
Shared_Dirty:        2048 kB
Private_Clean:      22224 kB
Private_Dirty:      40128 kB
Referenced:        110000 kB
Anonymous:          40128 kB
Swap:                8192 kB
SwapPss:             6144 kB
Locked:                 0 kB
";
        let r = parse_smaps_rollup(sample);
        assert_eq!(r.rss_kib, 128_400);
        assert_eq!(r.pss_kib, 94_210);
        assert_eq!(r.pss_dirty_kib, 41_200);
        assert_eq!(r.pss_anon_kib, 40_128);
        assert_eq!(r.pss_file_kib, 52_910);
        assert_eq!(r.pss_shmem_kib, 1_172);
        assert_eq!(r.private_dirty_kib, 40_128);
        assert_eq!(r.swap_kib, 8_192);
        assert_eq!(r.swap_pss_kib, 6_144);
    }

    #[test]
    fn parses_proc_stat_with_spaces_and_parens_in_comm() {
        let line = "4210 (Web Content (1)) S 4100 4100 4100 0 -1 4194304 123 0 0 0 145 37 0 0 20 0 14 0 987654 12345678 1000";
        let st = parse_proc_stat(line).expect("parse proc stat");
        assert_eq!(st.pid, 4210);
        assert_eq!(st.comm, "Web Content (1)");
        assert_eq!(st.ppid, 4100);
        assert_eq!(st.utime_ticks, 145);
        assert_eq!(st.stime_ticks, 37);
        assert_eq!(st.starttime_ticks, 987_654);
    }

    #[test]
    fn parses_psi_memory_some_and_full() {
        let sample = "\
some avg10=2.90 avg60=2.21 avg300=0.63 total=68775398
full avg10=2.26 avg60=1.72 avg300=0.49 total=55351257
";
        let psi = parse_psi_memory(sample);
        let some = psi.some.expect("some line");
        let full = psi.full.expect("full line");
        assert!((some.avg10 - 2.90).abs() < 1e-9);
        assert!((some.avg60 - 2.21).abs() < 1e-9);
        assert!((some.avg300 - 0.63).abs() < 1e-9);
        assert_eq!(some.total_us, 68_775_398);
        assert!((full.avg10 - 2.26).abs() < 1e-9);
        assert_eq!(full.total_us, 55_351_257);
    }

    #[test]
    fn parses_cgroup_v2_path_and_stats() {
        let cg =
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/omasium-agent-1.scope\n";
        assert_eq!(
            parse_cgroup_v2_path(cg).as_deref(),
            Some("/user.slice/user-1000.slice/user@1000.service/app.slice/omasium-agent-1.scope")
        );
        assert_eq!(parse_cgroup_limit("max\n"), Some(CgroupLimit::Max));
        assert_eq!(
            parse_cgroup_limit("536870912\n"),
            Some(CgroupLimit::Bytes(536_870_912))
        );

        let stat = parse_cgroup_memory_stat(
            "anon 104857600\nfile 20971520\nshmem 4194304\nkernel 8388608\nslab 2097152\npgmajfault 17\nworkingset_refault_anon 3\nworkingset_refault_file 9\n",
        );
        assert_eq!(stat.anon_bytes, Some(104_857_600));
        assert_eq!(stat.file_bytes, Some(20_971_520));
        assert_eq!(stat.shmem_bytes, Some(4_194_304));
        assert_eq!(stat.pgmajfault, Some(17));
        assert_eq!(stat.workingset_refault_anon, Some(3));
        assert_eq!(stat.workingset_refault_file, Some(9));

        let events = parse_cgroup_memory_events(
            "low 0\nhigh 2\nmax 0\noom 0\noom_kill 0\noom_group_kill 0\n",
        );
        assert_eq!(events.high, 2);
        assert_eq!(events.oom_kill, 0);
    }

    #[test]
    fn parses_and_deduplicates_asahi_aurora_and_amdgpu_drm_fdinfo() {
        let aurora_fd = "\
pos:\t0
flags:\t0400002
mnt_id:\t45
ino:\t404
drm-driver:\taurora
drm-client-id:\t12
drm-engine-vertex:\t0 ns
drm-total-system:\t92948112
drm-shared-system:\t16384
drm-resident-system:\t92948112
";
        let amdgpu_both = "\
drm-driver:\tamdgpu
drm-pdev:\t0000:03:00.0
drm-client-id:\t7
drm-memory-vram:\t102400 KiB
drm-total-vram:\t128 MiB
drm-resident-vram:\t100 MiB
drm-shared-vram:\t4 MiB
drm-memory-gtt:\t32768 KiB
";
        let i915_unresolved = "\
drm-driver:\ti915
drm-resident-system:\t16384 KiB
drm-active-system:\t4096 KiB
drm-purgeable-system:\t2048 KiB
";
        let a1 = parse_drm_fdinfo(aurora_fd).expect("aurora fdinfo");
        let a2 = parse_drm_fdinfo(aurora_fd).expect("duplicate aurora fdinfo");
        let amd = parse_drm_fdinfo(amdgpu_both).expect("amdgpu fdinfo");
        let intel = parse_drm_fdinfo(i915_unresolved).expect("i915 fdinfo");

        // Verify deprecated amdgpu vram alias was NOT double-counted, while gtt fallback WAS used.
        assert_eq!(amd.regions["vram"].total_bytes, 128 * 1024 * 1024);
        assert_eq!(amd.regions["vram"].resident_bytes, 100 * 1024 * 1024);
        assert!(!amd.regions["vram"].used_deprecated_alias);
        assert_eq!(amd.regions["gtt"].resident_bytes, 32_768 * 1024);
        assert!(amd.regions["gtt"].used_deprecated_alias);

        let snap = aggregate_drm_fdinfo(
            &[
                (100, 33, a1),
                (100, 34, a2),
                (101, 10, amd),
                (102, 5, intel),
            ],
            50,
            0,
        );
        assert_eq!(snap.drm_fds_found, 4);
        assert_eq!(snap.duplicate_drm_fds_skipped, 1);
        assert_eq!(snap.unresolved_identity_fds, 1);
        assert_eq!(snap.clients.len(), 3);
        // Aurora client 12 counted ONCE despite appearing on fds 33 and 34.
        assert_eq!(
            snap.totals_by_driver_region["aurora:system"].resident_bytes,
            92_948_112
        );
        assert_eq!(
            snap.totals_by_driver_region["aurora:system"].shared_bytes,
            16_384
        );
        assert_eq!(
            snap.totals_by_driver_region["i915:system"].resident_bytes,
            16_384 * 1024
        );
        assert_eq!(
            snap.totals_by_driver_region["i915:system"].active_bytes,
            4_096 * 1024
        );
        assert_eq!(
            snap.totals_by_driver_region["i915:system"].purgeable_bytes,
            2_048 * 1024
        );
        assert_eq!(
            snap.total_all_regions.resident_bytes,
            92_948_112 + 100 * 1024 * 1024 + 32_768 * 1024 + 16_384 * 1024
        );
    }

    #[test]
    fn parses_intel_i915_multi_region_fdinfo_with_client_dedup() {
        let i915_fd = "\
pos:\t0
flags:\t02100002
mnt_id:\t30
ino:\t398
drm-driver:\ti915
drm-client-id:\t555
drm-pdev:\t0000:00:02.0
drm-total-system0:\t50904 KiB
drm-shared-system0:\t30192 KiB
drm-active-system0:\t0
drm-resident-system0:\t48856 KiB
drm-purgeable-system0:\t160 KiB
drm-total-stolen-system0:\t0
drm-resident-stolen-system0:\t0
drm-engine-render:\t238472 ns
";
        let a = parse_drm_fdinfo(i915_fd).expect("i915 fdinfo");
        let b = parse_drm_fdinfo(i915_fd).expect("duplicate i915 fdinfo");
        assert_eq!(a.driver.as_deref(), Some("i915"));
        assert_eq!(a.client_id.as_deref(), Some("555"));
        assert_eq!(a.pdev.as_deref(), Some("0000:00:02.0"));
        assert_eq!(a.regions["system0"].total_bytes, 50_904 * 1024);
        assert_eq!(a.regions["system0"].resident_bytes, 48_856 * 1024);
        assert_eq!(a.regions["system0"].shared_bytes, 30_192 * 1024);
        assert_eq!(a.regions["system0"].purgeable_bytes, 160 * 1024);
        assert_eq!(a.regions["stolen-system0"].total_bytes, 0);

        let snap = aggregate_drm_fdinfo(&[(200, 34, a), (200, 87, b)], 20, 0);
        assert_eq!(snap.duplicate_drm_fds_skipped, 1);
        assert_eq!(snap.clients.len(), 1);
        assert_eq!(
            snap.totals_by_driver_region["i915:system0"].resident_bytes,
            48_856 * 1024
        );
        assert_eq!(snap.total_all_regions.resident_bytes, 48_856 * 1024);
    }

    #[test]
    fn ignores_non_drm_fdinfo() {
        let regular = "pos:\t0\nflags:\t0100000\nmnt_id:\t23\nino:\t9912\n";
        assert!(parse_drm_fdinfo(regular).is_none());
    }

    #[test]
    fn parses_zram_mm_stat_and_algorithm() {
        let line = "2843639808 1060771115 1080328192        0 3963879424     2000   391076    24774   201747\n";
        let algo = parse_zram_comp_algorithm("[lzo-rle] lzo lz4 lz4hc zstd deflate 842 \n");
        assert_eq!(algo.as_deref(), Some("lzo-rle"));
        let z = parse_zram_mm_stat("zram0", line, algo).expect("parse zram");
        assert_eq!(z.orig_data_size_bytes, 2_843_639_808);
        assert_eq!(z.compr_data_size_bytes, 1_060_771_115);
        assert_eq!(z.mem_used_total_bytes, 1_080_328_192);
        assert_eq!(z.same_pages, 2000);
        assert_eq!(z.pages_compacted, 391_076);
        assert_eq!(z.huge_pages, Some(24_774));
        assert_eq!(z.huge_pages_since, Some(201_747));
        let ratio = z.payload_compression_ratio.expect("payload ratio");
        assert!((ratio - 2.6807).abs() < 0.01);
        let eff = z.effective_compression_ratio.expect("effective ratio");
        assert!((eff - 2.6322).abs() < 0.01);
    }

    #[test]
    fn parses_meminfo() {
        let sample = "\
MemTotal:       15948800 kB
MemFree:          465920 kB
MemAvailable:    3189760 kB
Buffers:          102400 kB
Cached:          2048000 kB
SwapTotal:       7974384 kB
SwapFree:        4845936 kB
Shmem:           1048576 kB
";
        let m = parse_meminfo(sample).expect("parse meminfo");
        assert_eq!(m.mem_total_kib, 15_948_800);
        assert_eq!(m.mem_available_kib, 3_189_760);
        assert!((m.available_ratio - 0.20).abs() < 1e-6);
        assert_eq!(m.swap_total_kib, 7_974_384);
        assert_eq!(m.swap_free_kib, 4_845_936);
    }

    #[test]
    fn classifies_cef_zygote_forked_children() {
        let zygote_args = vec!["omasium-cef".into(), "--type=zygote".into()];
        let idle_threads = vec!["omasium-cef".into()];
        let renderer_threads = vec!["omasium-cef".into(), "Compositor".into()];
        let gpu_threads = vec![
            "omasium-cef".into(),
            "Chrome_ChildIOT".into(),
            "GpuWatchdog".into(),
            "VizCompositorTh".into(),
        ];
        let zygote_utility_threads = vec!["omasium-cef".into(), "Chrome_ChildIOT".into()];
        assert_eq!(
            classify_process_role(false, &zygote_args, &idle_threads),
            (ProcessRole::Zygote, None)
        );
        assert_eq!(
            classify_process_role(false, &zygote_args, &renderer_threads),
            (ProcessRole::Renderer, None)
        );
        assert_eq!(
            classify_process_role(false, &zygote_args, &gpu_threads),
            (ProcessRole::Gpu, None)
        );
        assert_eq!(
            classify_process_role(false, &zygote_args, &zygote_utility_threads),
            (ProcessRole::Utility, None)
        );
        let utility_args = vec![
            "omasium-cef".into(),
            "--type=utility".into(),
            "--utility-sub-type=network.mojom.NetworkService".into(),
        ];
        assert_eq!(
            classify_process_role(false, &utility_args, &idle_threads),
            (
                ProcessRole::Utility,
                Some("network.mojom.NetworkService".into())
            )
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_self_snapshot_collects_without_error() {
        let snap = collect_snapshot(std::process::id(), None);
        assert!(snap.page_size_bytes >= 4096);
        assert!(snap.process_tree.readable_processes >= 1);
        assert!(snap.process_tree.totals.pss_kib > 0);
        assert!(snap.process_tree.totals.rss_kib >= snap.process_tree.totals.pss_kib);
        assert!(snap.host_memory.is_some());
    }
}
