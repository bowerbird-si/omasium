# Phase 3 RAM Engine Early Probes — Empirical Hardware Report (Asahi ARM64)

17 December 2026 · Issue `BWB-1462` (`BWB-1463`–`BWB-1467`) · Spec: [docs/memory.md](memory.md) (§7.2, §7.3 B1, §8.1 E1–E5)

**Status · Measured empirical baseline on real Asahi Linux ARM64 (16 KiB pages) with pinned CEF `158.0.7`.** All numbers below were collected directly from `omasium-cef --probe-ram <case> --json` and [scripts/ram-probe](../scripts/ram-probe) against deterministic local fixtures (`omasium://journal/` and loopback HTTP origins `127.0.0.1`–`127.0.0.20` / `localhost`) with full Chromium sandboxing intact. No external internet requests were made.

## 1. Test Environment & Provenance

| Property | Measured Value |
| --- | --- |
| Hardware / OS | Apple Silicon (M1 Pro) · Arch Linux ARM / Asahi (`7.3.0-11-1-ARCH`, `aarch64`) |
| Page size | `16,384` bytes (`16 KiB`) |
| Physical RAM / Swap | `15,948,800 KiB` (`15.21 GiB` / `15,575 MiB`) · `/dev/zram0` `7,974,384 KiB` (`lzo-rle`, observed `2.79×–2.88×` effective ratio, `2.88×–2.92×` payload ratio) |
| Desktop / Graphics | Hyprland (`WAYLAND_DISPLAY=wayland-1`) · Mesa/Vulkan `aurora` DRM driver |
| Engine | Chromium `158.0.8127.108` · CEF `158.0.7` · API `15800` (`cef-rs` `158.1.1+158.0.7`) |
| Build mode | `dev` profile (`omasium-cef`), locked `Cargo.lock` SHA-256 `0fe8be2c8831adaaffc63471f1b690c9bad9ca893da7241dff19386ea5575841` |
| Systemd delegation | `systemd-run --user --scope -p MemoryAccounting=yes` **available and working** |
| Telemetry module | Pure-Rust [ram_telemetry.rs](../crates/omasium/src/ram_telemetry.rs) (no double-counting; parallel `smaps_rollup`, cgroup v2, deduplicated DRM fdinfo, zram `mm_stat`, PSI) |

> [!IMPORTANT]
> **Critical Linux telemetry & cgroup findings discovered during hardware probing:**
> 1. **Chromium D-Bus cgroup escape (`E5`):** Under systemd, CEF 158 / Chromium silently calls `org.freedesktop.systemd1.Manager.StartTransientUnit` over `DBUS_SESSION_BUS_ADDRESS` and moves the browser process PID into `app-org.chromium.Chromium-<pid>.scope`, splitting it out of our `systemd-run --user --scope` unit while leaving child processes in the original scope. Stripping `DBUS_SESSION_BUS_ADDRESS` inside the scope (`env -u DBUS_SESSION_BUS_ADDRESS`) keeps **100% of all processes** (`all_in_single_cgroup: true`) confined inside the worker scope.
> 2. **Zygote-forked process classification:** On CEF 158 Linux, the GPU process (`VizCompositorTh`/`GpuWatchdog`), renderers (`Compositor`), and zygote-forked utilities (`Chrome_ChildIOT`) all retain `--type=zygote` in `/proc/<pid>/cmdline`. Thread-name inspection in [ram_telemetry.rs](../crates/omasium/src/ram_telemetry.rs) cleanly separates roles without double-counting.
> 3. **Host `Pss_File` page-cache noise:** During testing, host `MemAvailable` ranged from `1.54–2.62 GiB` (`9.9%–16.8%`). Kernel file-cache reclaim caused `libcef.so` `Pss_File` to fluctuate independently of browser actions. Every conclusion below separates **`Pss_Anon` + `Private_Dirty`**, **`Pss_File`**, **DRM `aurora:system` residency**, and **cgroup v2 `memory.current`** per [docs/memory.md §7.2](memory.md#72-linux-telemetry-without-double-counting).

---

## 2. Executive Go / No-Go Summary

| Probe | Issue | Verdict | Key Empirical Finding | Architectural Action for Phase 3–9 |
| --- | --- | --- | --- | --- |
| **B1** | `BWB-1463` | **PASS (Baseline Established)** | 1-tab `omasium://journal/` = **404.92 MiB PSS** (`130.06 MiB` private dirty, `69.96 MiB` DRM, `0.0%` idle CPU). 20 distinct live tabs = **750.17 MiB PSS** (`+17.66 MiB/tab` marginal PSS, `334.07 MiB` DRM, `1,177.36 MiB` cgroup). | Validates one shared human host + lazy `T5` cold restore. Marginal cost per live tab (`~17–19 MiB` PSS + `~13 MiB` DRM) confirms 20+ live tabs require lifecycle & surface control. |
| **E1** | `BWB-1464` | **GO (`T2` Hide + `T3` CDP Freeze)** | `Page.setWebLifecycleState("frozen")` succeeded (`0 ms` reply), fired real DOM `freeze`/`resume` events, dropped target renderer CPU to **0 ticks** (while sibling kept ticking), woke in **12 ms** to first paint / **13 ms** to JS ready, and preserved form inputs + JS heap 100%. Immediate `Pss_Anon` drop is **~0 MiB** (RAM benefit comes from halting allocations/CPU so Linux can page cold anon to zram safely). | Enable `T2` hide + `T3` CDP freeze for eligible background tabs (after Phase 4 protection guards). Do not expect immediate anonymous RSS drop on freeze without OS pressure/zram paging; never use `Memory.forciblyPurgeJavaScriptMemory`. |
| **E2** | `BWB-1465` | **NO-GO (Keep Synthetic CDP Pressure Off)** | `Memory.simulatePressureNotification("moderate")` and `("critical")` returned `cdp_ok=true` and kept sentinels intact, but reclaimed **0.00 MiB** of `Pss_Anon` / `Private_Dirty` (`267.74 -> 267.88 -> 267.93 MiB`) while paging in `+18 MiB` of `Pss_File` per call across browser, GPU, and renderers. | Keep synthetic CDP pressure injection **disabled** in production (confirms [docs/memory.md §3.1](memory.md#31-engine-controls-and-their-limits)). Drive real Linux PSI tiers via Omasium's native `T2`/`T3`/`T4` & surface policies instead. |
| **E3** | `BWB-1465` | **GO Multi-Profile / NO-GO Relying on `ProcessPerSite` Packing** | Multiple `CefRequestContext` profiles (`profile-a`, `profile-b`, `private`) in one shared `omasium-cef` host are **100% isolated** (`is_same=false`, `is_sharing_with=false`, isolated cookies & `localStorage`, distinct sandboxed renderers). **However**, Alloy CEF 158 spawned **10 new renderers for 10 same-site tabs** across `default`, `ProcessPerSiteMainFrameThreshold/6`, and `localhost`. Disabling `SpareRendererForSitePerProcess` reliably removes 1 spare (`~6.5 MiB` anon/dirty). | Ship **one shared human host with per-profile `CefRequestContext`** (`cache_path` under `root_cache_path`, empty path for private). Do **not** assume `ProcessPerSiteMainFrameThreshold/6` packs top-level tabs in Alloy CEF 158; optionally evaluate `--disable-features=SpareRendererForSitePerProcess` for workers. |
| **E4** | `BWB-1466` | **GO (Mandatory Immediate Pool Retirement on Hide)** | At `1280×800@1×` (`accelerated_dmabuf`), hiding 4 of 5 views stopped hidden paints (`0` frames during 2s–10s) and retiring Omasium's 4 owned 3-slot Vulkan pools immediately freed **-65.77 MiB** `aurora:system` DRM (`82.21 -> 16.44 MiB` browser DRM, `-40` fds, `-72.52 MiB` cgroup) with **0 GPU copy errors** and **36 ms** reveal. At Retina `3456×2160@2×`, one 3-slot pool costs **87.56 MiB** (`29.19 MiB/slot`); retiring 4 pools immediately freed **-337.67 MiB** DRM (`-578.97 MiB` total by 10s as Chromium GPU later released `-241.31 MiB`). `WasHidden(true)` alone released **0.00 MiB** immediately. | **Retire owned Vulkan slot pools immediately on `WasHidden(true)`** (never rely on CEF `WasHidden` alone). Keep active accelerated panes bounded (≤2 visible panes per window) — 5 concurrent 2× Retina views saturated `1,209 MiB` DRM and caused transient copy errors until 4 were retired. |
| **E5** | `BWB-1467` | **GO (With Mandatory `DBUS_SESSION_BUS_ADDRESS` Strip)** | Solo confined external worker floor: **330.32 MiB PSS** (`120.71 MiB` anon, `94.64 MiB` privDirty, `0.00 MiB` DRM, **`155.14 MiB` cgroup current / `156.56 MiB` peak**) in headless software mode vs **404–411 MiB PSS** (`154 MiB` anon, `36.72 MiB` DRM, `247–348 MiB` cgroup) in Wayland OSR mode. All renderers passed strict sandbox checks (`NoNewPrivs=1`, `Seccomp=2`, isolated `pid`/`user`/`net` namespaces). | Launch external workers inside `systemd-run --user --scope -p MemoryAccounting=yes` **with `DBUS_SESSION_BUS_ADDRESS` unset** so Chromium cannot escape into `app-org.chromium.Chromium-*.scope`. Default headless software workers save **~75–81 MiB PSS**, **~37 MiB DRM**, and **~92 MiB cgroup** vs Wayland OSR when visual Watch is inactive. |

---

## 3. Probe B1 — 1-Tab, 5-Tab, and 20-Tab Idle Baseline

Command: `./scripts/ram-probe --no-build b1` (`1280×800 @ 1×`, Wayland OSR, confined via `systemd-run --user --scope` with `env -u DBUS_SESSION_BUS_ADDRESS`, `2.5 s` settle + `1.5 s` CPU window).

### 3.1 Distinct Origins (`b1_distinct`: `127.0.0.1`..`127.0.0.20`)

| Stage | Tabs | Procs (Rend) | PSS (MiB) | `Pss_Anon` | `Pss_File` | `Pss_Shmem` | `Private_Dirty` | `SwapPss` | RSS (MiB) | DRM `aurora` Res (MiB) | Cgroup Cur / Peak (MiB) | Idle CPU |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `host_0_tabs` | 0 | 8 (1) | 335.32 | 121.15 | 211.44 | 2.72 | 91.25 | 0.00 | 746.19 | 1.81 | 473.23 / 529.53 | 0.00% |
| `omasium://journal/` | 1 | 10 (3) | **404.92** | 155.26 | 241.38 | 8.26 | 130.06 | 0.00 | 1,001.67 | 69.96 | 588.97 / 641.63 | 0.00% |
| `tabs_1` (HTTP fixture) | 1 | 10 (3) | **414.56** | 164.46 | 241.31 | 8.78 | 139.63 | 0.00 | 1,016.06 | 85.68 | 575.94 / 641.63 | 0.00% |
| `tabs_5` (distinct) | 5 | 14 (7) | **492.50** | 222.35 | 241.61 | 28.53 | 214.16 | 0.00 | 1,551.00 | 125.02 | 703.92 / 706.28 | 0.67% |
| `tabs_20` (distinct) | 20 | 29 (22) | **750.17** | 426.24 | 221.56 | 102.37 | 480.41 | 0.00 | 3,475.27 | 334.07 | 1,177.36 / 1,178.94 | 1.99% |

* **Marginal PSS per added tab (`b1_distinct`):**
  * `1 -> 5` tabs: **`+19.49 MiB/tab`** PSS (`+14.47 MiB/tab` `Pss_Anon`, `+18.63 MiB/tab` `Private_Dirty`, `+9.84 MiB/tab` DRM resident)
  * `5 -> 20` tabs: **`+17.18 MiB/tab`** PSS (`+13.59 MiB/tab` `Pss_Anon`, `+17.75 MiB/tab` `Private_Dirty`, `+13.94 MiB/tab` DRM resident)
  * `1 -> 20` tabs: **`+17.66 MiB/tab`** PSS (plus **`+13.07 MiB/tab`** parallel DRM resident)
* **Per-role PSS breakdown at 20 distinct tabs (`750.17 MiB` total):**
  * `browser` (1): `148.3 MiB` · `gpu` (1): `163.5 MiB` · `renderer` (22): `376.1 MiB` (`17.1 MiB` avg/renderer) · `utility` (2): `39.5 MiB` · `zygote` (3): `22.6 MiB`
* **Sandbox & confinement:** `all_renderers_sandboxed = true` and `all_in_single_cgroup = true` at every stage.

### 3.2 Mixed Origins (`b1_mixed`: 8 same-site + 12 distinct-site)

| Stage | Tabs | Procs (Rend) | PSS (MiB) | `Pss_Anon` | `Pss_File` | `Private_Dirty` | `SwapPss` | DRM `aurora` Res (MiB) | Cgroup Cur / Peak (MiB) | Idle CPU |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `omasium://journal/` | 1 | 10 (3) | 404.13 | 155.75 | 240.12 | 130.61 | 0.00 | 69.96 | 342.22 / 343.20 | 0.00% |
| `tabs_1` | 1 | 10 (3) | 414.32 | 164.84 | 240.70 | 139.98 | 0.00 | 85.68 | 368.22 / 369.00 | 0.67% |
| `tabs_5` | 5 | 14 (7) | 491.24 | 222.34 | 240.38 | 214.11 | 0.00 | 125.02 | 489.94 / 490.55 | 0.67% |
| `tabs_20` | 20 | 29 (22) | 701.65 | 424.27 | 174.99 | 478.44 | 1.81 | 334.07 | 931.45 / 970.14 | 2.66% |

* **Observation:** `b1_mixed` spawned the exact same **22 renderers** and identical `Pss_Anon` (`424.27` vs `426.24 MiB`), `Private_Dirty` (`478.44` vs `480.41 MiB`), and DRM residency (`334.07 MiB`) as `b1_distinct`. The `-48.5 MiB` total PSS difference was solely `Pss_File` cache churn (`174.99` vs `221.56 MiB`). This aligns with E3 below: Alloy CEF 158 did not coalesce separate top-level `CefBrowser` tabs into shared renderers.
* **Comparison to [docs/memory.md §7.1](memory.md#71-quantitative-hypotheses):** The CEF helper tree alone for 1 presented `omasium://journal/` measured **404.92 MiB PSS** (`440 MiB` full-app trial ceiling leaves `~35 MiB` headroom for the GPUI desktop shell in debug mode — tight, requiring release-build verification once shell + helper are measured together). At 20 live local tabs, `750.17 MiB` helper PSS + `334.07 MiB` parallel DRM fits below the `1,150 MiB` PSS hypothesis for light local fixtures, but real heavy web SPAs will require `T3` freezing, `T4` hibernation, and `T5` cold restore.

---

## 4. Probe E1 — Lifecycle Probe (`WasHidden` + CDP `Page.setWebLifecycleState`)

Command: `./scripts/ram-probe --no-build e1` (target tab with 24 MiB dirty `Uint8Array`, form draft `<input>`/`<textarea>`, 100 ms `setInterval`, 60 fps canvas `rAF`; plus a live same-site sibling tab ticking every 100 ms).

### 4.1 Lifecycle Correctness & Latency

| Metric | Measured Result | Verdict |
| --- | --- | --- |
| CDP `Page.setWebLifecycleState("frozen")` | `cdp_freeze_ok = true` | PASS |
| CDP `Page.setWebLifecycleState("active")` | `cdp_thaw_ok = true`, reply **`0 ms`** | PASS |
| Wake latency: thaw -> first fresh paint | **`12 ms`** (trial gate: `< 100 ms`) | PASS |
| Wake latency: thaw -> JS `Runtime.evaluate` ready | **`13 ms`** (trial gate: `< 100 ms`) | PASS |
| DOM Page Lifecycle events fired (exact order) | `["visibilitychange:hidden", "freeze", "resume", "visibilitychange:visible"]` | PASS |
| Form `<input>` draft survived intact | `true` (`"Omasium E1 Draft Title — 16KiB Asahi"`) | PASS |
| Form `<textarea>` draft survived intact | `true` (exact multiline match) | PASS |
| JS sentinel & 24 MiB typed array intact (no reload) | `true` (`window.__omasiumSentinel.token === "alive-e1-42"`, `payload[4096] === 1`) | PASS |
| Target `rAF` ticks while hidden | `237 -> 238` (**0** steady-state rAF ticks; `0` paints while hidden) | PASS |
| Target `setInterval` (100 ms) ticks across ~4.5 s frozen window | `43 -> 45` (`+2` edge ticks vs `~45` expected if unfrozen) | PASS |
| Same-site sibling progress while target frozen | **`+45` ticks** (`sibling_progressed_while_target_frozen = true`) | PASS |

### 4.2 Process-Tree Telemetry & Per-Renderer CPU Isolation

| Stage | PSS (MiB) | `Pss_Anon` (MiB) | `Pss_File` (MiB) | `Private_Dirty` (MiB) | DRM Res (MiB) | Cgroup Cur (MiB) | Tree CPU % | Target Renderer Ticks (PID 325249) | Sibling Renderer Ticks (PID 325248) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `T0` Active | 465.58 | 193.96 | 249.99 | 181.09 | 61.07 | 462.38 | **17.31%** | 12 | 3 |
| `T2` Hidden (`WasHidden(true)`) | 436.17 | 194.53 | 220.07 | 181.67 | 58.83 | 406.66 | **3.99%** | 19 (`+7`) | 11 (`+8`) |
| `T3` Frozen (CDP `frozen` + 3 s settle) | 372.10 | 194.90 | 155.61 | 182.02 | 58.83 | 360.47 | **4.66%** | **19 (`+0`)** | 17 (`+6`) |
| `T0` Thawed + Revealed | 351.96 | 195.23 | 135.05 | 182.34 | 61.94 | 374.53 | **17.31%** | 24 (`+5`) | 22 (`+5`) |

* **Key insight:** Look at PID `325249` (target renderer, `34.4 MiB` private dirty) vs PID `325248` (sibling renderer, `9.8 MiB` private dirty). Across the entire `T3` frozen window, the frozen target renderer consumed **literally `0` kernel CPU ticks (`19 -> 19`)** while the sibling continued ticking (`11 -> 17`) and rendering. Tree-wide CPU dropped **-73% to -77%** (`17.31% -> 3.99%/4.66%`).
* **Honest memory attribution:** `Pss_Anon` (`193.96 -> 194.90 MiB`) and `Private_Dirty` (`181.09 -> 182.02 MiB`) did **not** immediately shrink upon CDP freeze; the observed `-93.49 MiB` total PSS reduction (`465.58 -> 372.10 MiB`) came from host file-cache reclaim of `Pss_File` (`249.99 -> 155.61 MiB`). This confirms the Edge/Omasium mental model: **T3 freezing eliminates CPU, timers, animations, and new allocations immediately with 12 ms instant wake, allowing Linux/zram to compress and page out the cold renderer's anonymous pages cleanly without waking it — whereas immediate hard RAM release requires T4 cooperative hibernation (`CloseBrowser`) or E4 GPU pool retirement.**
* **Caveat:** Because Alloy CEF 158 placed target and sibling in distinct renderers (`same_site_sibling_shared_renderer = false`), freezing a shared-renderer sibling (`window.open` / same `BrowsingInstance`) remains to be tested in Phase 4 (`E7`).

---

## 5. Probe E2 — Chromium Memory Pressure Behavior

Command: `./scripts/ram-probe --no-build e2` (4 distinct-origin tabs, each seeded with an 8 MiB BFCache predecessor + 16 MiB retained `Uint8Array` + 16 MiB collectible garbage + `1024×1024` canvas). One single `Memory.simulatePressureNotification` sent to tab 0 per level (never looped across targets).

| Stage | PSS (MiB) | `Pss_Anon` (MiB) | `Pss_File` (MiB) | `Private_Dirty` (MiB) | `SwapPss` (MiB) | DRM Res (MiB) | Cgroup Cur (MiB) | Sentinels Intact | Eval Latencies (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: | --- |
| Baseline `t=0 s` (no injection) | 415.63 | 267.63 | 123.81 | 255.58 | 0.00 | 109.14 | 531.84 | — | — |
| Baseline `t=3 s` (no injection) | 308.58 | 267.74 | 16.69 | 255.70 | 0.05 | 80.70 | 441.44 | — | — |
| After `moderate` (`t=500 ms`) | 318.31 | 267.81 | 26.35 | 255.77 | 0.05 | 87.44 | 522.17 | — | — |
| After `moderate` (`t=5 s`, reply `27 ms`) | 326.53 | **267.88** | 34.48 | **255.77** | 0.05 | 87.44 | 546.13 | `true` | `[17, 1, 0, 0]` |
| After `critical` (`t=500 ms`) | 337.09 | 267.92 | 45.01 | 255.80 | 0.05 | 87.44 | 583.13 | — | — |
| After `critical` (`t=5 s`, reply `0 ms`) | 344.42 | **267.93** | 52.32 | **255.81** | 0.05 | 87.44 | 598.94 | `true` | `[0, 0, 0, 0]` |

* **Per-process scope evidence (`moderate -> critical` to `t=5 s`):**
  * `moderate`: browser `+11.27 MiB`, GPU `+3.33 MiB`, NetworkService utility `+2.05 MiB`, all 6 renderers `+0.07..+0.36 MiB` (`Pss_File` code page re-faults).
  * `critical`: browser `+5.51 MiB`, GPU `+2.04 MiB`, all 4 active tab renderers `+2.58..+2.65 MiB` each (`31.7 -> 34.3 MiB`) while the 2 spare renderers moved `-0.03 / 0.00 MiB`. This proves the `critical` signal propagated across **all 4 active renderers in the host**, touching code pages in every one.
* **Go/No-Go Conclusion:** **NO-GO for enabling `Memory.simulatePressureNotification` in production.** Both levels yielded **0.00 MiB** of `Pss_Anon` / `Private_Dirty` reclaim on this workload while faulting in `+17.95 MiB` (`moderate`) and `+17.89 MiB` (`critical`) of `Pss_File` across browser, GPU, and renderers. This confirms [docs/memory.md §3.1 & §8.1 E2](memory.md#81-experiments-required-before-changing-defaults): leave synthetic CDP pressure disabled and act through Omasium's Linux PSI monitor + `T2`/`T3`/`T4` lifecycle and GPU pool retirement.

---

## 6. Probe E3 — Multi-Profile `CefRequestContext` & Process Model

Commands: `./scripts/ram-probe --no-build e3` plus follow-up `localhost` hostname controls (`e3-localhost-default`, `e3-localhost-t6`).

### 6.1 Multi-Profile `CefRequestContext` Isolation (Single Shared `omasium-cef` Host)

Created `profile-a` (`<root_cache_path>/profile-a`), `profile-b` (`<root_cache_path>/profile-b`), and `private` (`cache_path = ""`) inside one `omasium-cef` host and loaded the identical origin in all three:

| Isolation Invariant | Observed Result | Verdict |
| --- | --- | --- |
| `profile-a.is_same(profile-b)` | `false` | PASS |
| `profile-a.is_sharing_with(profile-b)` | `false` | PASS |
| `profile-a.is_sharing_with(private)` / `profile-b.is_sharing_with(private)` | `false` / `false` | PASS |
| `localStorage` isolation on identical origin (`alpha` / `beta` / `ephemeral`) | `true` (exact per-profile values, zero cross-talk) | PASS |
| `document.cookie` isolation on identical origin | `true` (exact per-profile cookies, zero cross-talk) | PASS |
| Distinct sandboxed renderer PID per context (`rend` count `a -> b -> priv`) | `5 -> 6 -> 7` (`4 -> 5 -> 6` without spare) | PASS |

### 6.2 Same-Site & Cross-Site Renderer Process Model Comparison (17 Tabs Total)

Each run started with 3 profile tabs (`profile-a`, `profile-b`, `private`), opened **10 same-site tabs** in `profile-a` (measuring before and after attaching CDP observers), then opened **4 cross-site tabs** (`127.0.0.2`–`127.0.0.5`).

| Variant | Origin Host | Extra Renderers (10 Same-Site) | Extra Renderers (4 Cross-Site) | Total Renderers (17 Tabs) | PSS @ 17 Tabs (MiB) | `Pss_Anon` @ 17 Tabs (MiB) | `Private_Dirty` @ 17 Tabs (MiB) | CDP Attach Changed Count? | All Sandboxed? |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | :---: | :---: |
| `default` | `127.0.0.1` | **+10** | +4 | 21 | 690.25 | 379.62 | 424.56 | No (`17 -> 17`) | `true` |
| `threshold6` (`ProcessPerSiteMainFrameThreshold/6`) | `127.0.0.1` | **+10** | +4 | 21 | 699.98 | 380.58 | 425.45 | No (`17 -> 17`) | `true` |
| `no_spare` (`--disable-features=SpareRendererForSitePerProcess`) | `127.0.0.1` | **+10** | +4 | **20** | 698.03 | **373.88** | **418.64** | No (`16 -> 16`) | `true` |
| `localhost_default` | `localhost` | **+10** | +4 | 21 | 629.31 | — | — | No | `true` |
| `localhost_threshold6` | `localhost` | **+10** | +4 | 21 | 611.38 | — | — | No | `true` |

* **Key empirical findings:**
  1. **Multi-profile single host is a clear GO:** One `omasium-cef` process cleanly hosts multiple persistent profiles + ephemeral private sessions with verified storage, cookie, and renderer isolation.
  2. **Alloy CEF 158 does NOT coalesce independent top-level `CefBrowser` tabs via `ProcessPerSiteMainFrameThreshold/6`:** Both `127.0.0.1` and `localhost` spawned 10 new sandboxed renderers for 10 same-site tabs regardless of threshold `6` or CDP attachment. Retain Chromium defaults (no speculative `ProcessPerSiteMainFrameThreshold/6` flag) and rely on `T5` cold restore + `T4` hibernation to cap live renderer count.
  3. **Disabling spare renderers (`SpareRendererForSitePerProcess`) works cleanly:** It reliably eliminates 1 spare renderer (`21 -> 20`, saving `~5.7–6.5 MiB` of `Pss_Anon` / `Private_Dirty` per host). Worth considering for external agent workers (`E5`), while keeping defaults on the human host until navigation latency is benchmarked.

---

## 7. Probe E4 — Hidden Surface Retirement & DRM / RSS Delta

Created **5 animated `requestAnimationFrame` views** with real Linux DMA-BUF `OnAcceleratedPaint` (`shared_texture_enabled = 1`) and 5 independent 3-slot `omasium::gpu::GpuFrameProducer` Vulkan pools (`aurora` driver, Apple GPU tiled compressed modifier `0x0c00000000000002`). Separated `WasHidden(true)` alone from Omasium pool retirement.

### 7.1 `1280×800 @ 1×` (`e4_surfaces_accel` — PASS, 0 GPU Copy Errors Across 1,417 Copies)

| Stage | Omasium Owned Pools (MiB) | Browser DRM `aurora` (MiB) | Chromium GPU DRM `aurora` (MiB) | Total DRM `aurora` (MiB) | Process PSS (MiB) | Cgroup Cur (MiB) | Open FDs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `all_5_visible` | 61.88 (`5 × 12.38`) | 82.21 | 164.91 | **247.12** | 454.74 | 560.69 | 245 |
| `after_was_hidden_only` (4 hidden, pools kept) | 61.88 | 82.21 | 164.91 | **247.12** (`0.00`) | 448.09 | 545.23 | 245 |
| `after_pool_retire_immediate` (4 pools retired) | **12.38** (`-49.50`) | **16.44** (`-65.77`) | 164.91 (`0.00`) | **181.36** (`-65.77`) | 431.07 | **472.72** (`-72.52`) | **205** (`-40`) |
| `after_2s` | 12.38 | 16.44 | 164.91 | **181.36** | 389.37 | 468.78 | 205 |
| `after_10s` | 12.38 | 16.44 | 164.91 | **181.35** | 285.72 | 518.30 | 205 |

* **Paint activity (`t=2 s .. 10 s`):** Visible view 0 painted **481 frames**; hidden views 1–4 painted **`0, 0, 0, 0` frames** (`hidden_views_stopped_painting = true`).
* **Reveal latency (view 1):** Recreated 3-slot Vulkan pool + `WasHidden(false)` + `Invalidate` -> fresh accelerated frame in **`36 ms`**.

### 7.2 Native Retina `1728×1080 @ 2×` (`3456×2160` — `e4-retina-2x` Stress Follow-Up)

| Stage | Omasium Owned Pools (MiB) | Browser DRM `aurora` (MiB) | Chromium GPU DRM `aurora` (MiB) | Total DRM `aurora` (MiB) | Cgroup Cur (MiB) | Open FDs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `all_5_visible` | 437.81 (`5 × 87.56`) | 400.18 | 809.31 | **1,209.48** | 1,440.88 | 244 |
| `after_was_hidden_only` (4 hidden, pools kept) | 437.81 | 400.18 | 809.31 | **1,209.48** (`0.00`) | 1,457.09 | 244 |
| `after_pool_retire_immediate` (4 pools retired) | **87.56** (`-350.25`) | **62.50** (`-337.67`) | 809.31 (`0.00`) | **871.81** (`-337.67`) | **1,133.81** (`-307.07`) | **203** (`-41`) |
| `after_2s` | 87.56 | 62.50 | 809.31 | **871.81** | 1,162.28 | 203 |
| `after_10s` | 87.56 | 62.50 | **568.00** (`-241.31`) | **630.51** (`-578.97`) | **939.86** (`-501.02`) | 203 |

* **Measured Apple tiled compressed 3-slot footprint at `3456×2160`:** `91,815,936` bytes = **`87.56 MiB`** per 3-slot pool (`29.19 MiB`/slot vs `85.43 MiB` linear estimate in [docs/memory.md §3.2](memory.md#32-owned-frames-wayland-and-gpui) — `+2.13 MiB` for 64×64 Apple tile alignment + compression metadata).
* **Critical stress observation (why `e4-retina-2x` marked `fail` on zero-error gate):** Running **5 simultaneous 60 fps `3456×2160` accelerated views** pushed DRM residency to **1.18 GiB** (`1.41 GiB` cgroup) on a host with only `~1.7 GiB` `MemAvailable`. During the 5-view burst, view 4 could only allocate 2 of 3 slots and each view logged `~104–112` copy errors. **Immediately after hiding and retiring 4 views (`-337.67 MiB` DRM immediately, `-578.97 MiB` by `10 s`), view 0 sustained 636 consecutive `3456×2160` frames cleanly and view 1 revealed in `32 ms`.**
* **Architectural conclusion:** **GO on immediate hidden GPU pool retirement (`E4`)** — it is the single largest instant RAM lever on Retina displays (`-337.67 MiB` immediate / `-578.97 MiB` by 10 s for 4 hidden 2× views). This also empirically validates bounding active Chromium panes to **≤2 visible panes per window** ([docs/memory.md §2.5](memory.md#25-integration-with-splits-reader-mode-and-tab-organization)).

---

## 8. Probe E5 — External Worker Floor & `systemd-run --user --scope` Cgroup v2

Measured isolated single-view disposable `omasium-cef --probe-ram e5-worker` instances launched both **solo from Python** (zero other `libcef.so` mappers) and via **`omasium-cef --probe-ram e5 --json`** (coordinator process links `libcef.so` without initializing CEF).

### 8.1 Solo External Worker Floor (Unshared `libcef.so`, Confined in `systemd-run --user --scope`)

| Worker Configuration | Ready (ms) | Procs (Rend) | PSS (MiB) | `Pss_Anon` (MiB) | `Pss_File` (MiB) | `Private_Dirty` (MiB) | RSS (MiB) | DRM Res (MiB) | Cgroup Cur / Peak (MiB) | Cgroup `anon` / `file` / `shmem` (MiB) | Idle CPU | Single Cgroup? | Sandboxed? |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: | :---: | :---: |
| `solo_default_fresh` (Wayland) | 66 | 10 (3) | **404.32** | 154.15 | 241.47 | 129.27 | 1,008.77 | 36.72 | **347.69 / 359.92** | `154.2 / 176.2 / 53.3` | 0.00% | `true` | `true` |
| `solo_default_warm` (Wayland) | 59 | 10 (3) | **411.07** | 153.84 | 248.55 | 128.92 | 1,007.03 | 36.72 | **247.42 / 248.34** | `153.9 / 73.4 / 53.3` | 0.00% | `true` | `true` |
| `solo_default_warm` (Hidden) | — | 10 (3) | 411.06 | 153.93 | 248.49 | 129.02 | 1,007.31 | **33.87** (`-2.85`) | **239.42 / 249.55** | — | 0.00% | `true` | `true` |
| `solo_headless_software` (`--ozone-platform=headless --disable-gpu`) | **42** | 11 (3) | **330.32** | **120.71** | 200.62 | **94.64** | 911.45 | **0.00** | **155.14 / 156.56** | `120.8 / 17.2 / 14.7` | 0.00% | `true` | `true` |

### 8.2 Coordinator Runs & Systemd Cgroup Escape Proof (`omasium-cef --probe-ram e5 --json`)

| Coordinator Sub-Run | Scope Confinement | Ready (ms) | PSS (MiB) | `Private_Dirty` (MiB) | DRM Res (MiB) | Cgroup Cur / Peak (MiB) | `all_in_single_cgroup` | Distinct Cgroups Observed |
| --- | --- | ---: | ---: | ---: | ---: | ---: | :---: | --- |
| `direct_default_fresh` | Inherited parent scope | 69 | 399.05 | 129.05 | 36.72 | 458.41 / 2,424.50* | `true` | 1 (parent `t3code-acp-*.scope`) |
| `direct_headless_software` | Inherited parent scope | 47 | 322.37 | 94.42 | 0.00 | 383.00 / 2,424.50* | `true` | 1 (parent `t3code-acp-*.scope`) |
| `systemd_scope_confined_default` | `systemd-run --user --scope` + `env -u DBUS_SESSION_BUS_ADDRESS` | 58 | 398.92 | 129.00 | 36.72 | **246.91 / 248.69** | **`true`** | **1 (`omasium-probe-e5-*.scope`)** |
| `systemd_scope_confined_headless_software` | `systemd-run --user --scope` + `env -u DBUS_SESSION_BUS_ADDRESS` | **28** | **322.45** | **94.59** | **0.00** | **150.73 / 153.03** | **`true`** | **1 (`omasium-probe-e5-*.scope`)** |
| `systemd_scope_with_dbus_escape_check` | `systemd-run --user --scope` (**WITH** `DBUS_SESSION_BUS_ADDRESS`) | 82 | 376.78 | 130.17 | 36.72 | **20.53 / 23.55** *(split!)* | **`false`** | **2 (`app-org.chromium.Chromium-337244.scope` + `omasium-probe-e5-*.scope`)** |

*\*Inherited parent scope `memory.peak` reflects prior build activity in the parent shell scope, illustrating why each worker MUST run in its own dedicated transient scope.*

* **Critical takeaways for Phase 9 external workers:**
  1. **True minimum isolated worker floor on Asahi 16 KiB:**
     * **Headless software worker** (`--ozone-platform=headless --disable-gpu`): **`~330 MiB` solo PSS (`~322 MiB` when sharing `libcef.so` text with human Omasium)**, **`~95 MiB` Private_Dirty**, **`0 MiB` DRM**, and **`~155 MiB` cgroup `memory.current` (`~157 MiB` peak)** when `libcef.so` is warm in page cache — beating the `250 MiB` incremental worker budget in [docs/memory.md §7.1](memory.md#71-quantitative-hypotheses) comfortably!
     * **Wayland GPU-capable worker** (needed for live Watch / WebGL): **`~404–411 MiB` solo PSS**, **`~129 MiB` Private_Dirty**, **`36.72 MiB` DRM**, and **`~248 MiB` warm / `~360 MiB` cold cgroup peak**.
  2. **Mandatory cgroup confinement invariant:** Always launch confined scopes with `DBUS_SESSION_BUS_ADDRESS` unset inside the scope (`env -u DBUS_SESSION_BUS_ADDRESS`) AND verify `all_in_single_cgroup == true` via `/proc/<pid>/cgroup` across descendants. Otherwise Chromium silently escapes into `app-org.chromium.Chromium-<pid>.scope` and bypasses per-worker `MemoryHigh=` / `MemoryMax=` limits!

---

## 9. Representative JSON Telemetry Output Excerpt

Excerpt from `e1_lifecycle.json` demonstrating parallel non-double-counted telemetry (`smaps_rollup`, cgroup v2, deduplicated `aurora` DRM fdinfo, zram `mm_stat`, host PSI):

```json
{
  "probe": "E1",
  "status": "pass",
  "cdp_freeze_ok": true,
  "cdp_thaw_ok": true,
  "cdp_thaw_reply_ms": 0,
  "first_paint_after_wake_ms": 12,
  "js_ready_after_wake_ms": 13,
  "dom_sentinel_survived": true,
  "draft_title_survived": true,
  "draft_body_survived": true,
  "lifecycle_events_observed": [
    "visibilitychange:hidden",
    "freeze",
    "resume",
    "visibilitychange:visible"
  ],
  "target_timer_ticks_before_freeze": 43,
  "target_timer_ticks_after_thaw": 45,
  "target_timer_ticks_during_frozen_window": 2,
  "target_paints_while_hidden": 0,
  "sibling_ticks_during_target_frozen": 45,
  "sibling_progressed_while_target_frozen": true
}
```

---

## 10. Caveats & Next Gates

1. **Helper-only scope:** These early probes exercise `omasium-cef` directly without the GPUI desktop shell process. Full-application B1 numbers (GPUI + wgpu swapchain + `omasium-cef`) will be established once the multi-tab shell host lands in Phase 4.
2. **Debug binary build:** Measured binaries were built in `dev` profile (`--features cef`); `release` builds will reduce Rust binary overhead slightly, while `libcef.so` (`2.54 GiB` minimal distribution) is already upstream-built.
3. **Host memory pressure variance:** Live developer session headroom was `9.9%–16.8%` `MemAvailable`, causing kernel file-cache eviction (`Pss_File` swings) during multi-second waits. All Go/No-Go conclusions therefore rely on `Pss_Anon`, `Private_Dirty`, DRM residency, cgroup `memory.current`/`anon`, and per-PID CPU ticks rather than raw total PSS alone.
4. **Architecture coverage:** Measurements cover **Asahi Linux ARM64 (`16 KiB` pages, `aurora` DRM)** only; x86_64 (`4 KiB` pages, Intel/AMD DRM) remains to be run with the exact same `scripts/ram-probe` harness before locking release ceilings.

## 11. Reproduction

```bash
# Unit tests for pure-Rust telemetry parsers
cargo test --locked -p omasium ram_telemetry -j 1

# Build omasium-cef reusing cached CEF 158 runtime (no 416 MiB re-download)
CEF_PATH=/home/ruttydm/Projects/omarchy-browser/target/cef/158.0.7/cef_linux_aarch64 \
  cargo build --locked --features cef --bin omasium-cef -j 1

# Run full B1 + E1-E5 hardware suite (writes per-probe JSON + summary.json)
./scripts/ram-probe --no-build all

# Or invoke individual probes directly with clean JSON stdout:
./target/debug/omasium-cef --probe-ram e1 --json \
  --ozone-platform=wayland --disable-features=WaylandFractionalScaleV1
./target/debug/omasium-cef --probe-ram e5 --json
```
