# Phase 3 · Compatibility Gates Matrix — Empirical Hardware Report (Asahi ARM64)

17 December 2026 · Issues: `BWB-1451` (`BWB-1452`–`BWB-1453`), `BWB-1454` (`BWB-1455`), `BWB-1457` (`BWB-1458`–`BWB-1461`)  
Specs: [implementation.md](implementation.md#phase-3-compatibility-decisions) · [cli.md](cli.md) · [phase-3-ram-probes.md](phase-3-ram-probes.md) · [phase-3-auth-extensions.md](phase-3-auth-extensions.md)

**Status · Measured empirical results on real Asahi Linux ARM64 (`16 KiB` pages, Apple M1 Pro) with pinned CEF `158.0.7` / Chromium `158.0.8127.108`.** All automated hardware numbers below were recorded directly by `omasium-cef --probe-compat <case> --json` and [scripts/compat-probe](../scripts/compat-probe) against deterministic local fixtures under [fixtures/compat-probe/](../fixtures/compat-probe/) with full Chromium Linux sandboxing intact and zero external internet requests.

> [!IMPORTANT]
> **Honest Scope Boundary:** Deterministic local engine probes prove what pinned CEF `158.0.7` can and cannot do on real Asahi `16 KiB` hardware, but they do **not** substitute for live internet site passes, interactive OS portal dialogs, or the `x86_64` (`4 KiB`) target. Every matrix below explicitly separates **`PASS`**, **`UNSUPPORTED / LIMIT`**, and **`UNTESTED`** items so Omasium never over-promises proprietary codecs, DRM, or unverified workflows.

---

## 1. Environment, Provenance & Reproducibility

Recorded on `2026-12-17T14:08:55Z` via `./scripts/compat-probe --no-build` against [compat_probe.rs](../crates/omasium/src/bin/omasium-cef/compat_probe.rs).

| Property | Measured Value |
| --- | --- |
| Hardware / CPU | Apple Silicon M1 Pro (`aarch64`, `10` logical cores) |
| OS & Kernel | Arch Linux ARM · `Linux 7.3.0-11-1-ARCH aarch64` |
| Kernel Page Size | **`16,384` bytes (`16 KiB`)** |
| Physical RAM (`MemAvailable` at run) | `15,948,800 KiB` (`15.21 GiB`) · `1,748,752 KiB` (`1.67 GiB`) available |
| Desktop / Graphics | Hyprland (`WAYLAND_DISPLAY=wayland-1`) · ANGLE / Mesa `Apple M1 Pro (G13S C0)` (`OpenGL ES 3.2`) |
| Rust Toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25) (Arch Linux rust 1:1.100.1-1.1)` |
| Pinned CEF / Chromium | `Chromium 158.0.8127.108 · CEF 158.0.7` (`cef` / `cef-dll-sys` `158.1.1+158.0.7`, `minimal` distribution) |
| `Cargo.lock` SHA-256 | `9034d7cce131574a8b5b4041057327c09b365fbcb4ffbad9a97649f9e854e929` |
| Leftover `omasium-cef` PIDs after suite | **`0`** |

<details>
<summary>Deterministic Fixture SHA-256 Hashes (<code>fixtures/compat-probe/</code>)</summary>

| Fixture | SHA-256 |
| --- | --- |
| `fixtures/compat-probe/cli-automation.html` | `38d46f33c0684ae155ab30b74daf65fa992fd33310b450fb68241efebce0f9b6` |
| `fixtures/compat-probe/child-frame.html` | `5ed9437bcaf68252932ec9e262bb5c192ec8fd61df0b9b9ec36a275b31f72685` |
| `fixtures/compat-probe/popup.html` | `fc37aefe7d1cc4fe983d299e0af09e636b900485c23b955281d23c7653159c4f` |
| `fixtures/compat-probe/navigated.html` | `abad0cac8a2e9985696b8828520bf4873b87d15e2067813e98ba704664f531b5` |
| `fixtures/compat-probe/worker-frame.html` | `3fa399b4da97f2917056595571e4c64e5bf0073d0cbaef30539578b63f02d5f1` |
| `fixtures/compat-probe/media-webgl-pdf.html` | `4de8d1bd3e5e1e9b6bce953df82d59077316d91de5b8235e0d4ff029131d22b0` |
| `fixtures/compat-probe/sample.pdf` | `1c094062d4434b383bedcfa126f77c0adcc5e56a328040f43f3584161ca50e99` |
| `fixtures/compat-probe/tone.wav` | `c2a15ce255fa06ed21855743df0e9c4e7b7212523479127787b73260e20ed366` |
| `fixtures/compat-probe/compute.wasm` | `27592a7be87f6d5502b1513178657fa1dd21f95812bb5669df9ef6a0766d28fb` |

</details>

---

## 2. Executive Go / No-Go Summary

| Gate | Issue(s) | Probe Case | Wall Time | Verdict (Asahi ARM64 16 KiB) | Key Empirical Outcome & Consequence |
| --- | --- | --- | ---: | --- | --- |
| **Visible-page CLI automation** | `BWB-1451`–`BWB-1453` | `cli-visible` | `2,942 ms` | **GO** *(with CDP `Target.setAutoAttach` for OOPIFs)* | Live visible OSR tab passed ARIA role/name locators (`heading`, `link`, `textbox`, `checkbox`, `button`), ambiguity detection (`2` candidates), 250 ms rerendered form + `StaleNode` rejection, same-origin & cross-origin OOPIF dynamic iframes, `window.open` OSR popup + `window.opener` round-trip, observed mutation wait (`219 ms`), mid-flight wait cancellation (`13 ms` ack, `0` post-cancel deliveries/mutations), and post-navigation `StaleDocument` rejection. **Critical finding:** CEF `OnAccessibilityTreeChange` omits dynamic child iframe trees and main-target `Page.getFrameTree` omits OOPIFs; in-process CDP `Target.setAutoAttach(flatten: true)` cleanly bridges cross-origin OOPIFs with zero open debugging port. |
| **Confined external worker** | `BWB-1454`–`BWB-1455` | `confined-worker` | `1,345 ms` | **GO** *(with `systemd-run` + `env -u DBUS_SESSION_BUS_ADDRESS`)* | Separate disposable `omasium-cef` worker ran `10/10` processes strictly inside one `systemd-run --user --scope` cgroup (`all_in_single_cgroup=true`), with `3/3` renderers passing strict Linux sandboxing (`NoNewPrivs=1`, `Seccomp=2`, `CapEff=0`, isolated `pid`/`user`/`net` ns), `0` extensions, `0` `/proc` references to dummy human profile, `file://` navigation blocked, `7` owned `640×400` BGRA frames streamed (`5` distinct animated checksums), desktop-controlled focus/blur/click verified, and immediate revocation cutting off `0` post-revoke frames / rejecting `2/2` post-revoke inputs with clean exit in **`167 ms`** and **`0`** surviving scope PIDs. |
| **Media, WebGL2, Wasm 16 KiB, PDF, Portals & Churn** | `BWB-1457`–`BWB-1461` | `sites-media-16k` | `1,479 ms` | **CONDITIONAL GO** *(Open codecs + PDF + WebGL2 + Wasm 16 KiB PASS; Proprietary H.264/AAC & Widevine DRM UNSUPPORTED in unbranded CEF)* | **PASS:** Hardware-accelerated WebGL2 (`ANGLE / Mesa Apple M1 Pro`, exact `readPixels`), Wasm streaming + `memory.grow` across `16 KiB` boundaries (`64 -> 256 KiB`), HTML5 `<audio>` WAV + WebAudio decode/synth, open codecs (**VP8, VP9, AV1 MP4/WebM, Opus, Vorbis, MP3, FLAC, WAV** + MSE + WebCodecs + EME ClearKey), **inline Alloy OSR PDF rendering** (`download_triggered=false`, exact blue/green sentinel pixel rasterization), all XDG desktop portals active (`FileChooser` v4, `ScreenCast` v6, `Camera` v1, `Notification` v1, `Print` v4 + PipeWire/WirePlumber), and 5× rapid confined worker churn (`0` zombies, `0` leaked FDs). **UNSUPPORTED in pinned minimal CEF 158:** H.264, HEVC/H.265, AAC, and Widevine DRM (`NotSupportedError`, no `libwidevinecdm.so`). |

---

## 3. Gate 1 — Visible-Page CLI Automation Feasibility (`BWB-1451` / `BWB-1452` / `BWB-1453`)

Command: `./target/debug/omasium-cef --probe-compat cli-visible --fixtures-dir fixtures/compat-probe --json` (`2,814 ms` inner / `2,942 ms` total, exit `0`, `ok: true`).

### 3.1 Pass / Fail / Untested Breakdown

| Check | Status | Measured Evidence |
| --- | :---: | --- |
| Visible offscreen CEF 158 tab paints real frame | **PASS** | `1024×768` Alloy OSR, `49,152` non-blank sampled pixels, checksum `dd4ac764255a2325` |
| ARIA role + accessible name locators (`A11yBridge`) | **PASS** | Located `heading` (`#27`), `link` (`#6`), `textbox` (`#73`), `checkbox` (`#74`), `button` (`#75`) on live `OnAccessibilityTreeChange` state |
| Ambiguous single-target detection | **PASS** | Querying `role=button name="Duplicate Action"` returned `2` candidates (`ambiguity_detected: true`) rather than clicking the first match |
| 250 ms async rerendered form (`StaleNode` + re-locate + submit) | **PASS** | Pre-rerender generation-1 textbox key rejected with `A11yActionStatus::StaleNode`; re-located generation-2 controls applied `SetValue("Asahi Tester")`, checkbox `Activate`, submit `Activate` -> DOM `generation=2, reviewer="Asahi Tester", approved=true, submitCount=1` + live AX status observed |
| Dynamic same-origin `<iframe>` (`127.0.0.1`) | **PASS** *(via CDP)* | `Page.getFrameTree` returned `frameId=2D07C83F...`; `Accessibility.getFullAXTree({ frameId })` returned `17` ARIA nodes; filled `"Same Origin Note"` (`"same-cdp-edited"`) & clicked `"Confirm Same Origin"` -> parent received `postMessage` (`clicks=1`, `note="same-cdp-edited"`) |
| Dynamic cross-origin OOPIF `<iframe>` (`127.0.0.2`) | **PASS** *(via flattened CDP session)* | `Target.setAutoAttach({ autoAttach: true, waitForDebuggerOnStart: false, flatten: true })` succeeded (`true`) and attached OOPIF `sessionId`; `Accessibility.getFullAXTree` over `sessionId` returned `17` ARIA nodes; filled `"Cross Origin Note"` (`"cross-oopif-edited"`) & clicked `"Confirm Cross Origin"` -> parent received `postMessage` (`clicks=1`, `note="cross-oopif-edited"`) |
| Spawned `window.open` popup + `window.opener` bridge | **PASS** | `LifeSpanHandler::on_before_popup` intercepted `/popup.html` (`count=1`) and created a real `480×360` Alloy OSR popup browser; popup painted (`1` frame), located `heading "Review Popup"` (`#94`) & `button "Approve From Popup"` on its own `A11yBridge`, activated it (`Applied`), delivered `window.opener.postMessage` token `"popup-ok-158"` to parent, and closed cleanly |
| Arm-before-trigger observed DOM mutation wait | **PASS** | Subscribed before clicking `"Trigger Async Update"` (200 ms page delay); live AX stream observed `"Async mutation observed"` in **`219 ms`** (`dom_async_ready: true`) |
| Mid-flight cancellable wait (`0` post-cancel effects) | **PASS** | Started 1,500 ms slow job, cancelled wait mid-flight at `300 ms`: wait returned `"cancelled"` in **`13 ms`**, and after waiting past the 1,500 ms page timer (`slow_job_completed_later_in_page: true`), observed **`0` deliveries after cancel** and **`0` post-cancel DOM mutations** |
| Post-navigation stale document-reference rejection | **PASS** | Clicked link `"Continue To Next Document"` (`doc1_id=1 -> doc2_id=2` at `/navigated.html`, heading `#110` found); replaying saved doc-1 `A11yNodeKey` returned **`StaleDocument { active_document: 2 }`** with `0` mutations on document 2 |
| Side-by-side Playwright CLI parity run (`docs/cli.md`) | **UNTESTED** | Deferred to Phase 9 (`cli.md` Playwright benchmark against the full `omasium` CLI binary & action catalog) |
| Native file-download + print-PDF CLI actions | **UNTESTED** | Deferred to Phase 5 / Phase 9 once download manager & grant broker land |

### 3.2 Critical CEF 158 Frame-Automation Finding for Phase 9

> [!IMPORTANT]
> **CEF 158 dynamic iframe accessibility behavior:**
> 1. `CefAccessibilityHandler::OnAccessibilityTreeChange` populated `child_tree_id` on both dynamically mounted `<iframe>` nodes in the main frame (`id=57 "Same Origin Panel"` -> `B9C53426...`, `id=58 "Cross Origin Panel"` -> `976C6855...`), **but `cef_a11y_tree_count` stayed `1`** — CEF 158 did not automatically stream child iframe `AXTreeUpdate` payloads into `OnAccessibilityTreeChange`.
> 2. Main-target CDP `Page.getFrameTree` returned the same-origin child `frameId` cleanly, **but omitted the cross-origin OOPIF `frameId` (`cdp_frame_id: null`)**.
> 3. **Verified architectural solution:** Calling `Target.setAutoAttach({ autoAttach: true, waitForDebuggerOnStart: false, flatten: true })` over CEF's in-process `CefBrowserHost::SendDevToolsMessage` (zero open remote debugging ports!) attaches flattened `sessionId` targets for cross-origin OOPIFs, enabling full ARIA role/name resolution (`Accessibility.getFullAXTree`) and live DOM interaction (`DOM.resolveNode` + `Runtime.callFunctionOn`) across **both** same-origin and cross-origin dynamic iframes on the actual visible OSR tab.

---

## 4. Gate 2 — Confined External Worker Owned-Frame Display & Isolation (`BWB-1454` / `BWB-1455`)

Command: `./target/debug/omasium-cef --probe-compat confined-worker --fixtures-dir fixtures/compat-probe --json` (`1,306 ms` inner / `1,345 ms` total, exit `0`, `ok: true`).

### 4.1 Confinement, Isolation & Sandbox Proof

| Invariant | Status | Measured Value |
| --- | :---: | --- |
| Dedicated transient scope (`systemd-run --user --scope`) | **PASS** | `omasium-compat-worker-422254.scope` (`MemoryAccounting=yes`, `TasksMax=256`) |
| Single cgroup across entire Chromium process tree | **PASS** | `all_in_single_cgroup: true` (`10/10` processes in 1 cgroup; `0` escapes into `app-org.chromium.Chromium-*.scope`) |
| `DBUS_SESSION_BUS_ADDRESS` stripped at launch | **PASS** | `dbus_env_before_cef_init: null`; Chromium itself then sets `DBUS_SESSION_BUS_ADDRESS=disabled:` across all `9` child/tree entries (`dbus_env_after_cef_init: "disabled:"`), preventing session bus & systemd1 escape |
| Chromium Linux renderer sandboxing (`3/3` renderers) | **PASS** | All `3` renderers (`PIDs 422361, 422387, 422432`): `NoNewPrivs=1`, `Seccomp=2`, `Seccomp_filters=1`, `CapEff=0`, isolated `pid`/`user`/`net` namespaces |
| Extensions disabled (`--disable-extensions`) | **PASS** | `extensions_disabled_verified: true` (`window.chrome.runtime.id` absent) |
| Disposable profile isolation vs dummy human profile (`0700`) | **PASS** | `root_cache_isolated: true` under `/tmp/om-cw-*/worker-disposable-home/cef-cache`; **`0`** `/proc/<pid>/{cwd,fd,maps,environ}` references to `dummy-human-profile`; `file://` navigation to `dummy-human-profile/human-secret.txt` blocked by `RequestHandler::on_before_browse` (`true`); secret bytes & mtime `100%` untouched |
| Live worker memory footprint (Wayland OSR) | **MEASURED** | `397.73 MiB` tree PSS · `255.25 MiB` cgroup `memory.current` |

### 4.2 Owned-Frame Streaming, Desktop Focus/Input & Immediate Revocation

| Phase | Status | Measured Evidence |
| --- | :---: | --- |
| Private Unix socket owned-frame stream (`0600`) | **PASS** | `7` verified `640×400` BGRA frames received before revoke (`bytes_and_checksum_verified: true`), **`5` distinct animated frame checksums** proving live owned buffer production |
| Desktop-process focus/blur & pointer routing | **PASS** | Parent-sent `SetFocus(true/false/true)` + `ClickAt(160, 80)` produced `clicks_applied: 1`, `focus_events: 1`, `blur_events: 1` inside the worker page |
| Immediate revocation & input/frame cutoff | **PASS** | `revoke_ack_received: true`; **`frames_after_revoke: 0`**; **`2/2` trailing post-revoke inputs rejected** (`inputs_rejected_after_revoke: 2`); graceful exit `code=0` in **`167 ms`** (`forced_stop_used: false`); **`0` surviving PIDs** in worker scope after 250 ms settle |
| GPUI takeover chrome & interactive prompt UX | **UNTESTED** | Deferred to Phase 5 / Phase 9 (this probe proves the engine worker transport, confinement, focus control, and hard cutoff contract beneath GPUI) |

---

## 5. Gate 3 — Everyday Sites, Media, Codecs, WebGL2, Wasm 16 KiB, PDF, Portals & Churn (`BWB-1457`–`BWB-1461`)

Command: `./target/debug/omasium-cef --probe-compat sites-media-16k --fixtures-dir fixtures/compat-probe --json` (`1,465 ms` inner / `1,479 ms` total, exit `0`, `ok: true`, `page_size_bytes: 16384`).

### 5.1 Graphics, Compute (16 KiB Pages), Audio & PDF Matrix

| Capability | Status | Measured Evidence on Asahi M1 Pro (16 KiB Pages) |
| --- | :---: | --- |
| **WebGL2 (Hardware GPU)** | **PASS** | `WebGL 2.0 (OpenGL ES 3.0 Chromium)` via `ANGLE (Mesa, Apple M1 Pro (G13S C0), OpenGL ES 3.2)`, `MAX_TEXTURE_SIZE=16384`; green triangle centroid `RGBA [46, 204, 113, 255]` and navy corner `[18, 28, 48, 255]` matched exact expected shader output |
| **WebAssembly on `16 KiB` pages** | **PASS** | `WebAssembly.instantiateStreaming` (`compute.wasm`, `application/wasm`) succeeded; `add(40, 2) === 42`; `WebAssembly.Memory` grew `65,536 -> 262,144` bytes (`16 × 16 KiB` host pages) with exact byte readback across all `16 KiB` boundaries (`checksum 612 == 612`) |
| **HTML5 `<audio>` + WebAudio DSP** | **PASS** | `<audio src="/tone.wav">` loaded metadata (`duration=0.25s`, `readyState=1`); `OfflineAudioContext` decoded `44,100 Hz` PCM WAV (`11,025` frames, `RMS=0.25894`) and synthesized `440 Hz` oscillator (`RMS=0.17678`); `AudioContext` present |
| **Inline PDF viewing (Alloy OSR)** | **PASS** | Direct navigation to `/sample.pdf` (`Content-Type: application/pdf`) rendered **inline** in CEF 158 Alloy OSR without triggering a download (`download_triggered: false`, `navigator.pdfViewerEnabled: true`, `mimeTypes['application/pdf']` present): `7` OSR paints at `800×600`, `4,547` sentinel-blue banner hits + `2,249` sentinel-green block hits (`81` distinct colors) |
| **Renderer sandboxing during media/PDF session** | **PASS** | `7/7` Chromium renderers passed full Linux sandbox invariants (`all_renderers_sandboxed: true`) |
| **5× Rapid Confined Worker Churn** | **PASS** | `5/5` cycles (`147–166 ms` each) in dedicated `systemd-run` scopes with `all_in_single_cgroup: true` & `all_renderers_sandboxed: true`; parent open FDs `6 -> 6` (**`fd_delta: 0`**), **`0` zombies**, **`0` stray children** |

### 5.2 Honest Codec, MSE, WebCodecs & EME/DRM Matrix (Pinned Minimal CEF `158.0.7`)

> [!WARNING]
> **Do NOT promise H.264, HEVC, AAC, or Widevine DRM playback on the current pinned upstream minimal CEF `158.0.7` binary!** Upstream Spotify CEF minimal builds compile with `proprietary_codecs=false` and ship no Widevine CDM. Below are the exact measured API answers on Asahi ARM64:

| Codec / System | MIME / Key System | HTML `canPlayType` | MSE `isTypeSupported` | WebCodecs `VideoDecoder` | Verdict |
| --- | --- | :---: | :---: | :---: | :---: |
| **VP8** | `video/webm; codecs="vp8"` | `"probably"` | — | — | **PASS** |
| **VP9** | `video/webm; codecs="vp09.00.10.08"` | `"probably"` | `true` | `true` | **PASS** |
| **AV1 (MP4)** | `video/mp4; codecs="av01.0.04M.08"` | `"probably"` | `true` | `true` | **PASS** |
| **AV1 (WebM)** | `video/webm; codecs="av01.0.04M.08"` | `"probably"` | `true` | `true` | **PASS** |
| **Opus (WebM / Ogg)** | `audio/webm; codecs="opus"` / `audio/ogg` | `"probably"` | `true` | — | **PASS** |
| **Vorbis (Ogg)** | `audio/ogg; codecs="vorbis"` | `"probably"` | — | — | **PASS** |
| **MP3 / FLAC / WAV PCM** | `audio/mpeg`, `audio/flac`, `audio/wav; codecs="1"` | `"probably"` | — | — | **PASS** |
| **H.264 (Baseline / High)** | `video/mp4; codecs="avc1.42E01E"` / `avc1.640028` | `""` *(empty)* | **`false`** | **`false`** | **UNSUPPORTED** *(unbranded CEF)* |
| **HEVC / H.265** | `video/mp4; codecs="hvc1.1.6.L93.B0"` | `""` *(empty)* | — | — | **UNSUPPORTED** *(unbranded CEF)* |
| **AAC-LC (MP4)** | `audio/mp4; codecs="mp4a.40.2"` | `""` *(empty)* | **`false`** | — | **UNSUPPORTED** *(unbranded CEF)* |
| **Theora (Ogg)** | `video/ogg; codecs="theora"` | `""` *(empty)* | — | — | **UNSUPPORTED** *(removed upstream)* |
| **EME ClearKey** | `org.w3.clearkey` (`video/webm; codecs="vp9"`) | — | — | — | **PASS** *(EME API active)* |
| **EME Widevine DRM** | `com.widevine.alpha` | — | — | — | **UNSUPPORTED** (`NotSupportedError`, `libwidevinecdm.so` absent) |

**Consequence & Path Forward:**
- Open-media sites serving VP9/AV1 + Opus (e.g., modern YouTube, PeerTube, documentation videos, WebRTC VP8/VP9/AV1/Opus) work out of the box on the pinned CEF 158 binary.
- Sites requiring **H.264/AAC MP4** (many embedded videos, livestreams, legacy clips) will **not** play unless Omasium ships a custom-built CEF with `proprietary_codecs=true ffmpeg_branding="Chrome"` (or FFmpeg licensing/distro build in packaging).
- Sites requiring **Widevine DRM** (Netflix, Spotify Web, Disney+, commercial streaming) are **explicitly unsupported** without a licensed Widevine CDM build (`enable_widevine=true` + ARM64 CDM provisioning). Keep these limits visible in release notes and alpha disclosures.

### 5.3 Read-Only XDG Desktop Portal & MediaDevices Audit (`0` Interactive Dialogs)

| Surface | Status | Measured Evidence |
| --- | :---: | --- |
| `org.freedesktop.portal.FileChooser` | **AUDITED (Ready)** | Version `4` (`OpenFile`, `SaveFile`, `SaveFiles`) |
| `org.freedesktop.portal.ScreenCast` | **AUDITED (Ready)** | Version `6` (`CreateSession`, `SelectSources`, `Start`, `OpenPipeWireRemote`; `AvailableSourceTypes=7` [Monitor\|Window\|Virtual], `AvailableCursorModes=3` [Hidden\|Embedded]) |
| `org.freedesktop.portal.Camera` | **AUDITED (Ready)** | Version `1` (`AccessCamera`, `OpenPipeWireRemote`; `IsCameraPresent=true`) |
| `org.freedesktop.portal.Notification` | **AUDITED (Ready)** | Version `1` (`AddNotification`, `RemoveNotification`) |
| `org.freedesktop.portal.Print` | **AUDITED (Ready)** | Version `4` (`PreparePrint`, `Print`) |
| User portal & media daemons | **AUDITED (Active)** | `xdg-desktop-portal`, `xdg-desktop-portal-hyprland`, `xdg-desktop-portal-gtk`, `pipewire`, `pipewire-pulse`, `wireplumber` all **`active`** |
| Browser `navigator.mediaDevices` (read-only) | **PASS (API + Enum)** | `isSecureContext=true`, `getUserMedia` & `getDisplayMedia` present, `enumerateDevices()` succeeded (`audioinput=3`, `audiooutput=4`, `videoinput=1`) without prompting |

### 5.4 Explicitly Untested Items (Honest Tracking)

| Area | Status | Reason & Planned Phase |
| --- | :---: | --- |
| Live internet sites (GitHub PRs, documentation sites, live T3 pages) | **UNTESTED** | Local-only deterministic probe by design (no external network dependencies); manual human smoke pass required in Phase 5 browsing alpha |
| Interactive desktop FileChooser / ScreenCast / Camera / Microphone grant flows | **UNTESTED** | Automated suite intentionally performs a read-only D-Bus portal & `enumerateDevices()` audit without popping interactive OS dialogs; end-to-end interactive permission & PipeWire capture verification belongs to Phase 5 |
| `x86_64` (`4 KiB` pages, Intel/AMD DRM) target | **UNTESTED** | Measurements above cover **Asahi Linux ARM64 (`16 KiB` pages)** only; run identical `./scripts/compat-probe` on `x86_64` before promoting daily-use status |
| Hardware video decode (VA-API / V4L2 request API) | **UNTESTED** | stderr noted `libva-v4l2request: detected 1 Request API decoder`, but live `<video>` hardware decode playback & frame-drop telemetry require real VP9/AV1 stream playback tests in Phase 5/8 |

---

## 6. Architectural Decisions & Consequences Locked by Phase 3

1. **Keep CEF `158.0.7` Alloy OSR as the engine for Phase 4–9:** All three remaining compatibility gates (`BWB-1451`, `BWB-1454`, `BWB-1457`) cleared cleanly on Asahi ARM64 (`16 KiB` pages) with no engine-blocking crash, 16 KiB page hazard, or sandbox regression.
2. **Phase 9 CLI automation architecture (`BWB-1451`):** Pair `A11yBridge` (`OnAccessibilityTreeChange` + document-versioned `A11yNodeKey` invalidation) with in-process `SendDevToolsMessage` (`Accessibility.getFullAXTree` for same-origin frames + `Target.setAutoAttach(flatten: true)` for cross-origin OOPIFs), never exposing a remote debugging port and never silently substituting a separate browser for the visible tab.
3. **Phase 9 external worker confinement (`BWB-1454`):** Launch every external worker inside a dedicated `systemd-run --user --scope` unit with `env -u DBUS_SESSION_BUS_ADDRESS` (which triggers Chromium's `DBUS_SESSION_BUS_ADDRESS=disabled:` tree-wide sentinel), `--disable-extensions`, disposable `HOME`/`XDG_*`/`root_cache_path`, and `RequestHandler` blocking `file://` access to human profiles.
4. **Media & DRM honesty (`BWB-1457`):** Ship Phase 5 human alpha clearly scoped to **open codecs (VP8/VP9/AV1/Opus/Vorbis/MP3/FLAC/WAV) + inline PDF + hardware WebGL2 + 16 KiB-safe Wasm**, while tracking custom `proprietary_codecs=true` CEF packaging separately and explicitly marking Widevine DRM as unsupported.

---

## 7. Reproduction

```bash
# Build omasium-cef reusing cached CEF 158 runtime (no 416 MiB re-download, -j 1 for 16 GiB RAM)
CEF_PATH=/home/ruttydm/Projects/omarchy-browser/target/cef \
  cargo build --locked --features cef --bin omasium-cef -j 1

# Run full Phase 3 Compatibility Gates suite (writes per-case JSON + summary.json, verifies 0 leftover PIDs)
./scripts/compat-probe --no-build

# Or run individual gates directly with clean JSON stdout:
./target/debug/omasium-cef --probe-compat cli-visible --fixtures-dir fixtures/compat-probe --json
./target/debug/omasium-cef --probe-compat confined-worker --fixtures-dir fixtures/compat-probe --json
./target/debug/omasium-cef --probe-compat sites-media-16k --fixtures-dir fixtures/compat-probe --json
```
