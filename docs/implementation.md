# omasium implementation plan

[Product plan](plan.md) · [Feature tree](features.md) · [Memory](memory.md) · [CLI contract](cli.md) · [Lua configuration](configuration.md) · [Decisions](decisions.md) · [Screen guide](../mockups/index.html)

**After v0.2.0** · Start with the [implementation roadmap](implementation-roadmap.md) and [X video and media plan](media-playback-plan.md) for proposed milestones, open regressions and release checks. The original phases below preserve the design and historical verification records, including [Phase 1](#phase-1-verification) and [Phase 2](#phase-2-wayland-composition-and-input).

## What we are building

A keyboard-first Wayland browser that opens on **Main**, ready to browse. A developer can keep a review queue pinned, preview a reference without losing a draft, and open it beside the draft in a real Hyprland window. A project can add a tab list, pins and an optional account. Everything works without a project.

A person can run the same actions from the UI, shell or Lua. A tool such as Codex running in T3 can separately ask to use an isolated browser session. Its tabs appear only while connected. The person can watch, pause, take over, lend selected text, complete a private step or disconnect. Omasium owns browser access. The external tool owns the conversation and the task.

| Product surface | First release behavior |
| --- | --- |
| Window | Page first, collapsible rail without a tabs heading, persistent site identity, right-hand tab inspector, private windows, drag and detach, session recovery. |
| Navigation | Direct Herdr Desktop chords, address and command palette, T3-style recent tabs, compact project dropdown, pins, previews and one-chord address copy. |
| Organization | Optional browser workspaces, independent project and Hyprland links, Main by default and explicit per-workspace profile assignment. |
| Desktop | Live Omarchy appearance, native windows, launcher results, Which Key integration, notifications and a quiet bar chip. |
| Automation | A discoverable command for every action, programmable page control, event streams, explicit grants and optional external MCP. |
| Recall | Local search by page, site, time, profile, workspace and reader. User-controlled retention, exclusion and deletion. |

The [feature tree](features.md) defines the first release and its optional features. No built-in agent runtime, chat, cloud sync, password vault or news feed. No second engine is required to ship.

## Architecture and ownership

Build the application in **Rust with Cargo and [GPUI](https://github.com/zed-industries/gpui)**. Test **Chromium** first through [CEF](https://github.com/chromiumembedded/cef) and [cef-rs](https://github.com/tauri-apps/cef-rs). GPUI draws the browser interface. CEF renders sites into surfaces the browser can display. The Rust core owns browser state and policy. Keep every dependency replaceable behind the smallest boundary its job requires.

```text
Human keyboard / pointer ──→ GPUI controls and trusted prompts
                                      │
External clients → omasium CLI ──→ Rust action catalog and broker ← Lua commands
   via optional MCP or directly       │
                 ┌────────────────────┼──────────────────────────┐
          State and history     Engine contract           Omarchy adapter
          SQLite and FTS5       ├─ human contexts         Hyprland, launcher
                                └─ isolated workers       Quickshell status
                                      │
                           CEF and Chromium processes
                                      │
                  Owned page frames and events → GPUI
```

A browser action carries an actor, target, typed arguments and a request ID. The broker decides what the caller may do. The engine reports support independently. Ordinary typing and scrolling go through the focused view’s input path. Never put frame pixels or every keystroke through the public CLI protocol.

### Suggested Cargo workspace

These are proposed responsibilities. Split crates where that keeps a dependency out of a binary or makes a boundary independently testable.

| Unit | Owns | Dependency rule |
| --- | --- | --- |
| `omasium-core` | Window, tab, profile and workspace state, pins, focus order, grants and transitions | Pure Rust. Test with simulated time, desktop events and engine events. |
| `omasium-protocol` | Versioned actions, argument and result definitions, capabilities, errors and events | Shared by the UI, CLI, broker, Lua host and MCP adapter. No graphics. |
| `omasium-engine` | Contexts, views, navigation, document identity, input, accessible reads, surfaces and teardown | Typed Rust interface plus a deterministic fake. No CEF handles in the public types. |
| `omasium-cef` | CEF lifecycle, request contexts, host calls, callbacks, Chromium subprocess dispatch and native buffers | Pin the binding and runtime together. Confine native calls and document any handwritten native shim. |
| `omasium-ui` | GPUI views, shortcuts, scene composition, focus, accessible controls and trusted prompts | Receives state and owned surfaces. No database or policy decisions in view code. |
| `omasium-omarchy` | Appearance, Hyprland, launcher, shortcut export, notifications and bar messages | Works with no mapping and tolerates missing shell services. Keep any Quickshell plugin small. |
| `omasium-store` and `omasium-config` | SQLite migrations, crash recovery, search, Lua evaluation and validation | Configuration, persistent state and engine-owned site data have separate lifetimes. |
| `omasium-broker` | Caller identity, local IPC, pending decisions, session lifetime and worker supervision | Recheck authority before dispatch and on asynchronous delivery. No public engine transport. |
| `omasium`, desktop host and worker entry points | One public launcher and CLI, graphical application, disposable external-session workers | Keep the short-lived CLI independent of graphics libraries. The optional MCP adapter invokes the CLI. |

Use one desktop process for human browsing with GPUI, the broker and CEF’s browser-side event handling. Give each persistent profile a single writer and a dedicated storage location. Give each private session a temporary context. Keep Chromium’s own process separation. Each external session adds a separately confined worker with its own CEF root and subprocesses. Process identities, profile IDs and workspace names are different things.

### Release sequence

| Phase | Requires | Deliverable |
| --- | --- | --- |
| [0](#phase-0-build-and-test-baseline) | Design | Repeatable builds and a hardware test matrix. |
| [1](#phase-1-one-live-page) | 0 | A page accepts input inside one GPUI window. |
| [2](#phase-2-wayland-composition-and-input) | 1 | Accelerated page, popups, input methods and accessibility. |
| [3](#phase-3-compatibility-decisions) | 1, verified again on 2 | Evidence for extensions, passkeys, workers and automation. |
| [4](#phase-4-browser-state-and-actions) | 0, can overlap 1–3 | Shared core, state, actions, owner CLI and Lua. |
| [5](#phase-5-browsing-alpha) | 2, 4 and basic compatibility from 3 | First human browsing alpha. |
| [6](#phase-6-omarchy-desktop) | 5 | A browser that follows the desktop. |
| [7](#phase-7-workspaces-and-accounts) | 5 and desktop events from 6 | Optional projects, profiles and workspace mapping. |
| [8](#phase-8-history-and-daily-use) | 5–7 and daily-use tests from 3 | Human daily-use beta. |
| [9](#phase-9-programmable-browser) | 3–5, expands through 8 | Full owner automation on the displayed tab. |
| [10](#phase-10-external-sessions) | 3, 6, 8, 9 | Supervised local clients with isolated tabs. |
| [11](#phase-11-sharing-and-private-steps) | 10 | Safe sharing, private hand-off and optional MCP. |
| [12](#phase-12-release-and-maintenance) | 8–11 | Packaged 1.0 and a tested update process. |
| [13](#phase-13-after-10) | Released baseline | Independent follow-up projects. |

**Critical path.** Prove the native page before investing heavily in chrome. Build the state model and CLI against fixtures in parallel. Start distribution and update trials in Phase 0. A failed worker test blocks external sessions while human browsing can proceed. A failed rendering or sandbox test blocks daily use on that target.

## Phase 0. Build and test baseline

Establish the Cargo workspace, formatter, lints, headless test job and a dependency record for Rust, GPUI, CEF, Chromium and the Rust binding. Record checksums, licenses, update source and whether each dependency is distributed or built. Keep CEF artifacts in a project build cache.

1. Define the two targets, x86_64 on native Wayland and real aarch64 Asahi with 16 KiB pages. Record the compositor, GPU, drivers, scale and page size for each run. Include a clean Omarchy install with no configuration overrides.
2. Build the GPUI window and validate packaging of the CEF library, helper executables, resources and locales. Verify native binaries load on the actual machines. [Asahi’s notes](https://asahilinux.org/docs/sw/broken-software/) explain why a successful ARM64 compile is insufficient.
3. Prepare deterministic local fixtures for a pull request, long article, multilingual editor, rerendering form, iframe, popup, file transfer, media, permission request and simulated private step. Use disposable profiles and synthetic data.
4. Define a result record per run with dependency revisions, hardware, fixture, expected result, actual result, timing, memory and failures. Give untested cases a distinct status.

### First machine inventory

Recorded on 2026-12-14. Both machines used the same Rust compiler, locked dependencies and fixture.

| Target | Observed environment | Still to prove |
| --- | --- | --- |
| Asahi aarch64 | Apple M1 Pro, 16,384-byte pages, Arch Linux ARM, Omarchy 4.6.1, Hyprland 0.57.2 on Wayland, 3456 × 2234 at 2×. Mesa and Vulkan Aurora `1:26.3.0_devel.20261205.235444.2ca4e495d9e-1`. | GPU page frame import, full input and accessibility. |
| x86_64 | AMD Ryzen 5 3600, 4,096-byte pages, Debian 13, Linux 6.12.118. Sway 1.10.1 with a virtual Wayland output at 1920 × 1200 and 2×. GPUI used llvmpipe with LLVM 19.1.7 and Mesa 25.0.7. | Physical display, hardware graphics, stock Omarchy, full input and accessibility. |

### First three changes

1. **0.1 · GPUI window, verified on Asahi.** Pin the Rust and GPUI versions. Open one native Wayland window with a focusable address field and a local placeholder. Verify keyboard focus, resize, 2× text clarity, redraw and clean exit on Asahi. Include a headless state test and run formatting and lint checks. Keep this first build independent of CEF.
2. **0.2 · CEF package, verified on Asahi.** Verify that the matching Chromium library, helpers, resources and locales load on the target. Display the engine version in diagnostics. Record exact package revisions and any platform blocker.
3. **0.3 · Repeatability, verified on both CPUs.** Run the same fixture smoke test from clean builds on both machines. Record failures separately from untested combinations.

**Done when** a second clean checkout can reproduce the build and fixture tests. Each target has evidence for loading the binaries or an explicit blocker. An incompatible Asahi binary triggers a compatible build investigation before UI expansion.

### Phase 0.1 verification

Built locally on 2026-12-14 with Rust and Cargo 1.100.1, GPUI and `gpui_platform` 0.3.0, and `gpui-base` 1.0.0. The three UI crates are Apache-2.0 and built from crates.io sources. [Cargo.lock](../Cargo.lock) records versions and checksums. The [toolchain file](../rust-toolchain.toml) pins the compiler and tools.

| Environment | Check | Result |
| --- | --- | --- |
| Native Hyprland | Launch `omasium://about` and inspect the surface at 2× | GPUI reported the Apple M1 Pro GPU (G13S C0). A 640 × 380 logical window produced a sharp 1280 × 760 capture. Gruvbox and JetBrainsMono Nerd Font at 12 px matched the desktop. |
| Isolated Sway on the same host, software rendering | Use Ctrl+L, type each local address, press Enter, focus the page link with Tab, and activate it. Try a web address, then Esc. Close by shortcut and through the compositor. | Both local pages opened. The web address left the current page in place. Esc restored its address. Ctrl+W, Ctrl+Q and compositor close each exited cleanly. |
| Isolated Sway with temporary XDG directories | Resize down to 320 × 280, change scale between 1×, 1.5× and 2×, replace the theme and change font size while editing. | The window redrew, kept the draft and fit the details at 15 px. Gruvbox and Flexoki Light loaded live. A malformed palette preserved the last valid theme. |
| No display | Run the [build checks](../README.md#check-the-build) with display variables unset for the tests. | Formatting, Clippy and five tests passed. Launching the GUI without a display exits with a Wayland diagnostic. |

### Phase 0.2 verification

On 2026-12-14 the [engine check](../README.md#check-chromium) passed on the same Asahi machine. No 16 KiB startup blocker was found for this build. The GPUI window remains independent of the optional engine download.

| Component | Pinned input | Source and handling |
| --- | --- | --- |
| Rust binding | `cef` and `cef-dll-sys` 158.1.1+158.0.7, `download-cef` 3.0.1 | [cef-rs](https://github.com/tauri-apps/cef-rs), MIT or Apache-2.0. Cargo builds these locally and [locks their checksums](../Cargo.lock). |
| CEF | 158.0.7+g8900448, API 15800, [revision 8900448](https://github.com/chromiumembedded/cef/tree/89004482e7003e635a6178275ac8c294c1512103) | Prebuilt Linux ARM64 minimal package from the [CEF build index](https://cef-builds.spotifycdn.com/index.html). CEF uses the BSD license in the archive. |
| Chromium | 158.0.8127.108, [revision 5ff9b21](https://chromium.googlesource.com/chromium/src/+/5ff9b21a37fbc784561076fb23670ae4694bb605) | Included in CEF. Retain the archive's `LICENSE.txt` and `CREDITS.html` with the third-party notices for distribution. No binaries ship in this repository. |

The verified archive is `cef_binary_158.0.7+g8900448+chromium-158.0.8127.108_linuxarm64_minimal.tar.bz2` (435,642,106 bytes). The upstream SHA-1 is `3631929f252895b585ed044fa4c3ee26d1d6727d`. The measured SHA-256 is `db98ffce22dc76d5cadc4a5ca3df0b861a17515d597d05112c7966511352e405`. Cargo extracted the verified archive under `target/cef/158.0.7` and staged the runtime next to the executable. All ten runtime files and 220 locale packs matched the extraction byte for byte.

| Check | Observed result |
| --- | --- |
| Native loader and diagnostics | All ELF load segments in the helper, sandbox executable, libcef, bundled Vulkan loader and SwiftShader library had 64 KiB alignment. The helper checked the loaded library's API hash, commit and version numbers against the binding and headers. `omasium://about` showed both runtime versions at 2× on Hyprland. |
| Chromium startup | Six Wayland runs with X11 unset and six headless runs passed. Each used a fresh temporary home and profile. The bundled `chrome-sandbox --get-api` returned 1. No sandbox-disabling flag or system permission change was needed. |
| Resource loading | The Chromium zygote (child process launcher) mapped the staged libcef, ICU data, V8 snapshot, both scale packs, main resource pack and en-US pack. CEF returned the English Cancel label and 1,662 bytes of license text. Other languages were checked as files only. |
| Failure handling and shutdown | Missing-helper and missing-locale tests failed as expected. A long temporary directory originally exceeded Chromium's socket path limit. A short private directory under `/tmp` fixed it. The launcher removes it after the check. No helper processes remained after the runs. |
| One warm diagnostic run | Wall time 214 ms. Linux reported 215,248 KiB peak RSS for the largest child via `RUSAGE_CHILDREN`. This includes startup, checks and shutdown. It gives no estimate of whole-browser memory or page load time. |

The [package probe](../crates/omasium/src/bin/omasium-cef.rs) checks Linux procfs mappings to catch silent resource fallback. Headless checks disable the GPU. The native run leaves GPU selection to Chromium. Phase 0.2 stops at startup and shutdown.

### Phase 0.3 verification

The [smoke runner](../scripts/smoke) builds and checks Omasium with the lockfile enforced. [Run it with `--clean`](../README.md#reproduce-the-smoke-test) for a temporary export of HEAD. Reports record the inputs, platform, wall time, peak RSS, exit status and which checks ran. An attempted check that exits unsuccessfully is **failed**. A check skipped for lack of a display or an earlier build failure is **untested**.

**Test contract.** The [review fixture](../fixtures/review.html) is compiled into the helper. It exercises a pull request, long article layout, multilingual text, form replacement, an iframe, WAV metadata and a simulated private dialog. It checks the presence of popup, file and permission controls without opening a popup, transferring files or requesting permission. The [CEF client](../crates/omasium/src/bin/omasium-cef/fixture.rs) waits for the page's success signal and an 800 × 600 frame with a matching green pixel. It then closes the browser and waits for CEF's close callback before shutdown.

**Inputs.** Both first builds used fresh exports of the build inputs from `b6c080b` with empty Cargo target directories and CEF caches. Cargo could reuse registry sources. The machines used Rust and Cargo 1.100.1, GPUI 0.3.0, CEF 158.0.7 and Chromium 158.0.8127.108. The SHA-256 values were identical for the lockfile (`15c26bba4d0c4f893a0a4e3f167b7d53dec71943bb9e854036592a853204c575`) and fixture (`5580ee73a45f76da5af2820e3e7480e05b72d848970833bfb06e77e145a03e2b`). The ARM64 archive matched Phase 0.2. The x86_64 minimal archive was `c3000d1c405d083ecc8607908a1c211a1ea069c208a129de32d1fdf462381085` (SHA-256).

**Results on 2026-12-14.** The first build includes the CEF download. The fixture numbers cover one subsequent invocation of the complete check, including startup and shutdown. Memory is the Linux peak RSS of the largest process reported by child resource accounting. Neither the build nor the fixture measurements represent interactive browsing performance.

| Check | Asahi aarch64 · 16 KiB | Debian x86_64 · 4 KiB |
| --- | --- | --- |
| Clean build | Passed, 306.88 s, one job | Passed, 301.22 s, four jobs |
| Formatting, Clippy with warnings denied, headless Rust suite | Passed, 9 tests | Passed, 9 tests |
| Headless fixture | Passed, 249 ms, 189,296 KiB | Passed, 214 ms, 182,460 KiB |
| Wayland fixture | Passed on Hyprland, 437 ms, 238,976 KiB | Passed on Sway's virtual output, 282 ms, 196,584 KiB |
| Three extra runs in each mode | 6 passed, no helpers left | 6 passed, no helpers left |

**Window check.** In separate Sway sessions with empty user configuration directories, both GPUI windows opened at 960 × 600 logical pixels and 2×. Ctrl+L, typing `omasium://about` and Enter showed the expected versions. Ctrl+Q exited cleanly. The Asahi Sway run used Sway 1.12 and llvmpipe with LLVM 23.1.5. The regular Hyprland session used the M1 Pro GPU. Both isolated windows used the Gruvbox fallback. Debian needed temporary development libraries and compositor tools extracted into a user directory.

**Regression fixed.** Closing synchronously inside a software paint callback triggered SIGTRAP on Asahi. The failing instruction resolved to Chromium's `WebContentsImpl` destructor. Posting close to the next CEF UI task fixed the reproducer, including four consecutive headless runs. The Rust suite now covers this path.

**Untested in Phase 0.3.** The x86_64 account lacked access to the physical graphics device. EGL reported that limitation, and the virtual Wayland session rendered in software. A fresh Omarchy installation, physical x86_64 display and GPU, hardware page sharing, sandbox enforcement and interactive browser workflows remain open. No system configuration or device permissions were changed.

## Phase 1. One live page

1. Open a GPUI window with a browser-owned origin field. Integrate CEF initialization, subprocess entry, message scheduling and orderly shutdown. Avoid a busy polling loop.
2. Create a windowless browser for a temporary context. Paint the local article from software buffers, navigate to the form, type, scroll, resize, go back and close. Keep the CPU path available for diagnostics.
3. Report committed origin, title, loading, failure and renderer exit events. Track the tab and document generation. Handle navigation during close and a renderer crash without losing the host.
4. Verify the [Chromium Linux sandbox](https://chromium.googlesource.com/chromium/src/+/HEAD/sandbox/linux/README.md) with the packaged helper arrangement. Use controlled fixtures until that is verified.

**Done when** the same window opens and closes repeatedly on both targets, input goes to the visible page, the origin follows committed navigation and no child process survives a clean exit. Capture the first performance baseline. Software frames alone do not qualify for daily use.

### Phase 1 verification

On 2026-12-14 both machines ran the same Rust sources from `94d688b` and the [interactive runner](../scripts/live-smoke) from `7889c2c`. Both used the locked debug build, Rust 1.100.1, GPUI 0.3.0, CEF 158.0.7 and Chromium 158.0.8127.108. Formatting, Clippy with warnings denied, all 13 engine-enabled tests and the existing offscreen fixture passed on both. The shell-only suite also passed on Asahi.

**How a page reaches the window.** The [GPUI shell](../crates/omasium/src/web.rs) owns the 42-pixel toolbar and the editable address. It opens a private socket pair to the [helper](../crates/omasium/src/bin/omasium-cef/live.rs). The helper’s main thread runs CEF’s blocking message loop. A reader posts input, resize, navigation and close tasks to that thread. EOF schedules close and the final browser callback ends the loop before CEF shutdown. The host waits for the helper before removing its temporary home.

Each socket belongs to one tab lifetime. The main frame’s post-commit load callback advances the document number. A requested address stays provisional until commit. The host drops the old image, rejects earlier document and viewport updates and sends the current document number with input. The helper ignores input for a superseded document. A renderer exit clears the surface and leaves the browser controls available for reload.

**What passed.** Each machine opened three fresh windows under private Sway with a virtual output, pixman and software GPUI rendering. Asahi used Sway 1.12 with 16 KiB pages. The Debian x86_64 machine used Sway 1.10.1 with 4 KiB pages. Both started at 960 × 640 logical pixels and 1×. The resize test used 1560 × 1040 physical pixels and 2×.

| Exercise | Result on both targets |
| --- | --- |
| [Journal](../fixtures/journal.html) and [note form](../fixtures/draft.html) | The article painted below the toolbar. Page Down scrolled it. Tab and Enter followed the article link. Text, punctuation and a newline reached the two fields. Submitting changed the window title. |
| Resize, history and address | The form survived resize. Back, Forward and Ctrl+L followed the expected five main-frame commits. Separate pointer runs confirmed link clicks, switching fields, wheel scrolling and rejection of an external address. |
| Renderer failure | Terminating the active test renderer produced an exit event and a reload action. Ctrl+R committed a fresh document and restored the article in the same GPUI window. |
| Shutdown | Three clean exits per machine, including Ctrl+R immediately followed by Ctrl+W. No observed child or process in the window’s private session survived. The helper reported clean CEF shutdown each time. |

**Renderer sandbox evidence.** The test follows the packaged helper’s descendants. On this build the renderer command line can retain the zygote designation, so the runner identifies helper processes with a Chromium `Compositor` thread. Each launch found three such processes, including spare renderers. They had distinct user, PID and network namespaces from the host, zero effective capabilities, `NoNewPrivs=1`, `Seccomp=2` and at least one seccomp filter. The crash test also confirmed that the selected process hosted the visible page. These are observations of [Chromium’s Linux sandbox layers](https://chromium.googlesource.com/chromium/src/+/HEAD/sandbox/linux/README.md) on the pinned package. They do not establish confinement of the browser process, every utility or future agent profiles. No sandbox exception or system permission change was used.

**First performance baseline.** The runner samples the log every 25 ms from process launch until GPUI receives the initial software frame. The figures include process startup and exclude display presentation. The memory reading sums proportional set size (PSS) from Linux `smaps_rollup` across 11 processes after the journal settles. Idle CPU uses one second of process-tree CPU ticks, expressed as a percentage of one core. Each triplet is in launch order.

| Measurement | Asahi M1 Pro | x86_64 Ryzen 5 3600 |
| --- | --- | --- |
| First frame, ms | 734 / 580 / 329 | 1410 / 1132 / 831 |
| Process-tree PSS, KiB | 582842 / 566326 / 565284 | 552916 / 534365 / 536699 |
| Idle CPU, % | 0 / 0 / 1 | 0 / 0 / 0 |

**Limits.** These three samples use fresh profiles with uncontrolled filesystem caches. A zero CPU sample means no tick was measured in that interval. Both test sessions used software display paths. The current transport copies the whole BGRA surface and allows one unread message in the host queue. The helper caps frames at 64 MiB. On these 2× outputs CEF supplied logical-size pixels, so page text appeared softer than the GPUI toolbar. A strict physical-size check originally left the viewport blank. The renderer now accepts either matching logical or scaled dimensions. Phase 2 must establish native-resolution output, GPU synchronization, input latency, IME, accessibility and physical-display behavior. Neither arbitrary websites nor persistent accounts are enabled.

## Phase 2. Wayland composition and input

See the [detailed plan and Asahi results](phase-2.md). A temporary probe received a single-plane, compressed BGRA DMA-BUF on the M1 Pro. The same test found that Chromium rendered at 1× even when asked for 2×. The current prototype still uses software frames.

| Step | Evidence to collect |
| --- | --- |
| [2.1 · Frame diagnostics](phase-2.md#21-make-frame-production-observable) | Repeatable software and accelerated reports on both GPU targets. Record callback, scale and import results separately. |
| [2.2 · Geometry](phase-2.md#22-fix-scale-and-geometry) | Sharp output at 100%, 125% and 200%, with correct hit testing before and after a monitor move. |
| [2.3 · GPU ownership](phase-2.md#23-prove-buffer-ownership-outside-the-window) | An image owned by Omasium stays intact after CEF has reused the source. |
| [2.4 · GPUI presentation](phase-2.md#24-draw-the-owned-image-in-gpui) | The same image draws under GPUI overlays with bounded memory and responsive controls. |
| [2.5 · Popups and pointer](phase-2.md#25-compose-overlays-and-route-pointer-input) | Each click reaches one intended target. Selection, drag, gestures and dismissal work across surfaces. |
| [2.6 · Text entry](phase-2.md#26-keyboard-text-input-and-clipboard) | Real IME composition, keyboard layouts, clipboard and browser shortcuts preserve focus and insert text once. |
| [2.7 · Accessibility and recovery](phase-2.md#27-accessibility-and-recovery) | Orca can operate the form. Failure, suspend and display changes leave the shell usable and release old resources. |

**Done when** a long page and video scroll under an open overlay without stale frames, misdirected clicks or sustained full-frame CPU copies. Repeat after monitor changes, sleep and GPU recovery. Log input latency, missed frames and retained buffers. If the graphics path fails, isolate the missing import or synchronization step and test one bounded renderer change. Reopen the embedding decision before taking on a permanent graphics fork.

## Phase 3. Compatibility decisions

Run the expensive uncertainty checks early. Carry the results into packaging and regression tests. Run each workflow against the exact windowless build intended for release.

| Question | Evidence required | If it fails |
| --- | --- | --- |
| Can people use passkeys? | Test registration, sign-in, cancellation, retry and account choice across all three Linux paths in [auth-extensions.md](auth-extensions.md#4-three-path-linux-passkeys--webauthn-phase-3-gate): MV3 Main World extension passkeys (incl. dual-extension conflict warning), hardware FIDO2 key (`hidraw`) and phone hybrid QR (BlueZ caBLE v2) via transient Chrome-style Wayland popup (or Rust CTAP2 + GPUI Passkey Sheet contingency). Use a controlled origin, then an opt-in real-world service. | Publish individual results. Without a working Linux path, keep daily-use status blocked. |
| Can essential extensions work? | Test a password manager requiring native messaging (**1Password**, **Bitwarden**, **KeePassXC-Browser**) and verify the GPUI Extension Host ([auth-extensions.md](auth-extensions.md#2-lean-gpui-extension-host--linux-native-messaging)) plus the optional zero-extension `omasium-vault` CLI/socket bridge. Exercise CRX3 unpack, permissions, OSR `default_popup` GPUI popover, `NativeMessagingHosts` (incl. `/etc/1password/custom_allowed_browsers`), restart, updates, disable and removal. [CEF’s Alloy UI limits](https://github.com/chromiumembedded/cef/issues/3859) make loading alone inconclusive. (Ad/tracker blocking runs natively in Rust via [shield.md](shield.md).) | Record exact unsupported functions. Fall back to `omasium-vault` for password autofill if a vendor extension trips Alloy quirks, or revisit the embedder if a required workflow cannot run. Keep the original day-one goal visible in release decisions. |
| Can the visible page support the CLI? | On a local fixture, identify a control by role, handle a dynamic frame and popup, cancel a wait and verify that the watched page changed. | Report the missing operation. Test the binding separately from the native host before changing engine. |
| Can a separate worker display safely? | Prototype a disposable worker’s owned frames, focus changes and shutdown with synthetic data. Keep prompts and takeover in the desktop process. | Try a separately supervised window with the same trusted controls. Defer external access if both fail. |
| Will everyday sites work? | Test GitHub, documentation, a T3 page, PDF, video, audio, WebGL, camera, microphone, screen sharing and desktop file pickers. Record codec and DRM limits. | Track each combination. Do not promise support for unverified media or proprietary components. |

**Done when** both targets have a written pass, failure or explicit deferral for each workflow and a named consequence for each failure. A limited human alpha can proceed with known gaps. Never promote a partial result to full extension or automation compatibility.

## Phase 4. Browser state and actions

Start against a fake engine after Phase 0. Integrate with the live page as soon as Phase 1 works.

1. Model windows, ordered tabs, recent order, navigations, pins, [pinned folders and global pins](organization.md), `opener_tab_id` parent tracking, profiles, workspaces, [tiered tab lifecycle and protection states](memory.md#2-tiered-tab-lifecycle-state-machine) and optional project links. Keep stable IDs separate from visible positions, and model each window’s visible content slot to support both single tabs and [bounded 2-pane splits](windows.md#4-phase-4-core-model-actions-shortcuts-and-lua-config). A navigation gets a fresh document identity even when the URL is unchanged.
2. Define action IDs, typed inputs and outputs, targets, permissions, availability, confirmation rules, cancellation and emitted events. Implement opening, activating and closing a tab end to end. Enforce one registration for the keyboard, palette, CLI and Lua. Require each subsequent feature to extend that catalog and its tests.
3. Build the public launcher and local command client. Bare `omasium` opens or focuses a human window. Use a versioned protocol over a local Unix socket. Pair owner controllers explicitly. Return approval-required, pending, unsupported, denied, stale-target, timeout and disconnected outcomes. A denied command cannot open a human window as a fallback.
4. Implement a versioned SQLite schema for human state, ordered restore, transactional migrations and recovery after interruption. Use stable ULID primary keys, hybrid logical clock (HLC) timestamps and soft-delete tombstones on syncable tables (tabs, folders, pins, Saved bookmarks, Reading List, per-host [Shield](shield.md) overrides, and canonical-URL/pin-bound owner-only [Notes](right-panel.md#3-notes-the-7th-primitive-owner-only-markdown)) so [multi-device sync](sync.md#3-sync-ready-data-model-phase-4-foundation) drops in later without a schema rewrite. Keep browser site data under its owning engine profile. Do not persist private tabs, loan contents or active grants in restore records.
5. Host the [Lua configuration](configuration.md) in Rust. Validate the candidate before applying it, identify field errors, retain last good settings and make effective values inspectable. Separate loading settings from running workflows. Start without a file. Never load a repository’s Lua automatically.

**Done when** a shortcut, palette action, authorized CLI request and Lua command produce the same state transition. A delayed result for a closed tab is ignored. Corrupt settings and an interrupted migration preserve existing data or open a clear recovery path. Headless tests run without GPUI or CEF.

## Phase 5. Browsing alpha

**Target screens** · [Main](../mockups/main.html) · [Tab details](../mockups/main.html?panel) · [Palette](../mockups/palette.html) · [Recent tabs](../mockups/switcher.html) · [Keys](../mockups/keys.html)

1. Launch straight into Main. Draw the quiet vertical rail, page, origin and optional right inspector. Keep site identity visible when folded and the full address inspectable. Hide disconnected CLI surfaces completely.
2. Implement URL entry, explicit search, back, forward, stop, reload, zoom, find, links, new windows, tab creation, reordering, duplication, closing and reopening. Handle popups, page dialogs, errors, expired pages, loading and renderer recovery. Prevent restore loops.
3. Implement the [direct key map](plan.md#direct-keys). Ctrl+L selects the URL. Ctrl+K searches locally. Ctrl+Shift+P narrows to commands. Freeze Ctrl+Tab order until release. Use Ctrl+digits for human tabs and Ctrl+PageUp/Down for visual order. Reveal hints on a held Ctrl, preserve Ctrl+Space and respect IME, layout and site overrides.
4. Add persistent pins with independent home URLs, reset, temporary link previews, keep-as-tab, one-chord address copy and open beside. Preserve drafts, focus and scroll on dismissal. Follow the [Arc workflow tests](arc-research.md#three-everyday-browsing-checks).
5. Add private windows, ordinary session restore, uploads, transient Download Pill + `Archive → Downloads` (`Ctrl+J`) with cancellation, copy path, and Private-history exclusion ([downloads-media.md](downloads-media.md#1-downloads-zero-permanent-top-bar-clutter--developer-drag-out)), PDF viewing, printing, per-tab mute (`Alt+Shift+M`), and folded-rail Audio Pill + Media Popover. Implement site controls for camera, microphone, location, notifications, clipboard and screen sharing. Connect permission decisions to the requesting site and profile. Show transport errors and handle external protocols explicitly.
6. Make it practical to try the browser. Add desktop launch, URL and file opening, an opt-in default-browser path, a clean external-open action, and inspectable settings for search, startup, downloads, site permissions and clearing browsing data.
7. Cover the everyday controls outside the visual mockups. Add per-tab audio mute and playback indication, page source and developer tools for the human owner, HTML bookmark import/export, native Rust [Shield](shield.md) (`omasium-shield` via `adblock-rust` with per-site toggles and live blocked log in `About`), the lean GPUI Extension Host & optional `omasium-vault` autofill picker ([auth-extensions.md](auth-extensions.md) — `0` default / max `2` pinned top-bar slots left of `◨•`, unpinned extensions & site permissions unified in `About`), and the T3-style [Right Panel](right-panel.md) (`About · Note · Read · Saved · Agent` + `Ctrl+Alt+E` Maximize, triggered from top-right `◨•` alongside top-left `◧` on the fixed 30 px top chrome bar) plus unified Archive scopes (`Ctrl+H`) to manage saved pages independently of open pins. Preserve browser-owned prompts during fullscreen and when a popup asks to open another application.

**Done when** a user can review a pull request, preview documentation, keep a second tab, download a report, restart and return to the same ordinary session. A private window leaves no restorable session or history. Test the folded rail, a narrow tile, page fullscreen, keyboard-only operation and crash recovery. Ship this as an opt-in alpha with the compatibility report.

## Phase 6. Omarchy desktop

1. Build the Rust appearance adapter against fixture copies of the [desktop theme inputs](configuration.md#configuration-model). Observe the current theme directory and generation. Merge palette, surface values and user overrides. Resolve fontconfig aliases, text scale, spacing and Hyprland rounding. Keep theme changes independent of page navigation.
2. Apply semantic roles to controls, active rows, popups, focus, errors and waiting states. Retain shape or text alongside color. Test Gruvbox, Tokyo Night and Flexoki Light, user overrides and transitions through temporarily missing files.
3. Make detaching and opening beside create real Wayland windows. Preserve actual profile, page, draft and tab identity when moving views. Use Hyprland for tiling, output placement and focus. Resolve the display and local workspace slot at focus time. Add keybind-only floating **Little Omasium** (`app_id = omasium-peek`, `Super+Alt+B` / `Super+Ctrl+B`, zero-reload `Ctrl+O` Promote, `ephemeral_history = true`) and the 4-stage `xdg-open` pipeline (Shield unwrap, built-in OAuth Callback Guard, exact-URL tab reuse, `activate`/`background` focus — never spawning Little Omasium on ordinary external clicks) per [routing-peek.md](routing-peek.md).
4. Offer an opt-in launcher index and labelled global shortcut export for Which Key. Publish only eligible human titles, safe origins and focus IDs. Keep Super+digits with the compositor. Handle unavailable shell integrations gracefully. Prepare the notification and [bar chip](../mockups/bar.html) contract with synthetic events. Keep the chip absent during normal browsing. Add GPUI Wayland outbound download drag-out (`wl_data_source` `text/uri-list`), native `org.mpris.MediaPlayer2.omasium` (`mpris_private = "hide"`), and native GPUI floating Picture-in-Picture (`app_id = omasium-pip`, `Ctrl+Alt+P`, opt-in Auto-PiP `"off"` by default) matching Omarchy's pinned `+pip` Hyprland rules per [downloads-media.md](downloads-media.md).

**Done when** a theme and font change during a draft preserves focus and text. Unplugging a monitor and switching desktops cannot switch the account, duplicate a window or open a browser unexpectedly. The launcher can focus the correct existing tab and never lists private content.

## Phase 7. Workspaces and accounts

**Target screens** · [Dropdown](../mockups/workspaces.html) · [Assignment](../mockups/main.html?workspace=shell&panel)

1. Support plain windows, optional named workspaces, pins and independent links to a Git repo, T3 project or development machine. Links are labels and destinations. Adding a link grants no access to the project or browser.
2. Create and manage profiles, default to Main, and allow several workspaces to share one profile. Resolve the profile before creating each view. Show actual and assigned profiles when they differ. Reassignment affects new tabs. Reopening an existing tab elsewhere requires an explicit choice.
3. Anchor the project dropdown to the rail. Show a check on the current workspace, the profile and Alt shortcut on each row, and the focused account and display below. Use Ctrl+Shift+J, arrows, first letter, Enter, Escape and Alt+digits. Keep search in the palette.
4. Map a workspace to an optional display and desktop slot. Implement first-match Lua site routing rules (`host`, `path`, `source_app`, `scheme`), `omasium route test`, 1-click `About`/`Ctrl+K` rule creation, non-hijacking internal hints, undoable cross-profile route toasts, and explicit multi-profile disambiguation for ambiguous external links per [routing-peek.md](routing-peek.md#4-declarative-lua-site-routing-rules-air-traffic-control-done-right). Persist stable identities across rename, unlink, restore and hotplug. Require confirmation and a recovery plan for profile deletion.

**Done when** Reading and shell share Main, ginger uses Studio, and both accounts stay distinct after a restart. Change ginger’s assignment during editing. Only new tabs follow it. Repeat with no mapping and no project. Run the [Lua acceptance checks](configuration.md#acceptance-checks).

## Phase 8. History and daily use

1. Record ordinary visits by actual profile, optional workspace, reader, time, site, title and cleaned location. Exclude sensitive paths and query data. Store short page excerpts only by site opt-in. Exclude private visits, form values, loans and private steps.
2. Build the SQLite FTS5 index, [memory view](../mockups/history.html) and palette results. Apply visibility filters before ranking, result counts, snippets or suggestions. Provide keyboard filters, reopen, forget, site exclusion and clear-scope confirmation. Use a 30-day default. Test deletion and index rebuild.
3. Complete the human workflow for each verified extension and passkey combination. Surface capabilities and unsupported cases clearly. Recheck media, file handling, permission revocation, per-profile site data clearing and recovery from a missing profile.
4. Run the complete human browser without any automation client attached. Measure startup, scrolling, input latency, idle CPU, memory, battery impact and recovery after suspend. Tune background view creation, throttling, Linux PSI escalation and restore per [memory.md](memory.md#82-delivery-gates) without discarding drafts or pinned state.

**Done when** the user can work through a normal day, find yesterday’s review, forget it and verify that suggestions no longer reveal it. Restore after an unclean exit and verify private exclusions. Require the sandbox, accelerated rendering, accessibility and a functioning Linux passkey path on every target labelled daily-use. Resolve essential extension failures explicitly before promoting the beta.

## Phase 9. Programmable browser

Start the page automation work once the core controls a real page. Finish catalog coverage as the desktop, workspace and memory actions land.

1. Complete [CLI discovery](cli.md#coverage-by-release), direct verbs, `omasium call`, typed help and stable errors. Expose supported operations separately from grants. Generate a report of shipped actions missing an owner invocation or an explicit human decision step.
2. Connect the [CEF host](https://cef-builds.spotifycdn.com/docs/148.0/classCefBrowserHost.html) to typed actions on the actual displayed tab. Support navigation, frames, popups, dialogs, readable Markdown, scoped accessibility snapshots, locators, input, assertions and approved file transfers. Identify incomplete or ambiguous results. Invalidate document references on navigation.
3. Add condition-based waits, deadlines, cancellation, batches, JSON results, JSON Lines events, binary capture output and persistent stdio. Subscribe before triggering a change. Never blindly retry a submission. Keep raw engine debugging interfaces internal.
4. Implement `omasium run` with Lua files or stdin for branching, loops, waits and structured results. Keep custom page logic and advanced diagnostics in explicitly authorized, disposable development contexts. Limit each workflow to the caller’s authority.
5. Exercise the same controlled tasks through Playwright and omasium. Record equivalent, partial, missing and intentionally human-only operations per engine. Include dynamic frames, a rerendered form, an ambiguous control, a popup, a download, screenshot, PDF output and cancellation.

**Done when** an approved owner can run the complete [CLI release checks](cli.md#release-checks) applicable to local control, then add a new workflow without modifying the browser. The screen and CLI agree on the tab, document and result. A separate test browser never substitutes for the visible tab.

## Phase 10. External sessions

**Target screens** · [Connected window](../mockups/main.html?connected) · [Watch and take over](../mockups/agent.html) · [Desktop chip](../mockups/bar.html)

1. Implement explicit local pairing and a browser-issued session identity. Show caller, machine, requested sites, operation and expiry. A short-lived CLI process may exit while its approved owning connection remains active. Never infer authority from a label or tab number.
2. Start a separately confined worker for each session with an empty profile, no human profile directories, no extensions and explicit [cgroup v2 worker budgets and idle policies](memory.md#5-external-worker-efficiency). Validate files, network scope, desktop access and IPC boundaries independently of Chromium’s own sandbox. Keep untrusted web content outside the trusted prompt surface.
3. Start with look-only access to the approved origin. Ask separately for actions, approved workflow scope, captures, files or history. Apply the [permission contract](plan.md#default-contract-for-external-agents) to redirects, frames, popups, pending operations, event streams and late responses. Never grant a broader scope automatically.
4. Label connected tabs without renumbering human tabs. Show recent browser requests and grants in the right inspector. Keep watch inert. Takeover suspends dispatch and delivery before human input is enabled. Hand back explicitly. Disconnect revokes access and ends only that browser session.
5. Connect notifications, launcher focus and the global bar chip. Distinguish working ▸, waiting ⏸, problem ● and human control. Hide idle state and suppress details when locked. Add scoped search for separately approved client history. A past visit opens a page, never a live connection.

**Done when** two clients can work on different sites while a person browses Main. Revoke one in the middle of input, capture and a wait. No later result or input crosses that boundary. The other session and human tabs survive. Repeat for lock, crash, expiry, navigation and disconnect. If any boundary fails, keep external control disabled.

## Phase 11. Sharing and private steps

1. Build [Lend this tab](../mockups/permission.html). Pick the recipient, account, origin and selected text. Preview the exact filtered output and label redaction best effort. Default to denial and distinguish a one-shot copy from a live loan.
2. Tie live reads to the selected region and document for at most ten minutes. End on ambiguity, replacement, navigation, timeout, revoke or receiver loss. A loan supplies no page control or access to the source profile. If region tracking is unreliable, ship send-once only and disclose the limitation.
3. Implement the [private hand-off](../mockups/handoff.html) on the real site. Suspend outside reads, commands, streams, captures and indexing before prompting. Show requester, committed origin, route and grant in trusted browser UI. Escape dismisses the notice and keeps the decision pending. Decline after five minutes without a decision.
4. Keep completion and resume separate. Require a clear account and destination. Show exactly what access will return. A resumed signed-in read lasts at most ten minutes or until the session ends. Show persistent identity, countdown and revoke. Never replay a queued action.
5. Offer an optional external MCP stdio adapter over the same CLI catalog. Reuse the same prompts, cancellation and result filtering. It cannot grant permissions or talk directly to the renderer.

**Done when** a controlled hand-off fixture proves private fields and events never reach clients or history. Change the selected region during a loan and the destination during a hand-off. Both must stop safely. Repeat the CLI interruption checks via MCP. Disconnect leaves the external tool’s process running.

## Phase 12. Release and maintenance

1. Produce Arch packages for each passing architecture. Include desktop entries, icons, URL handlers, CLI help and completion, optional desktop integration, required CEF resources and dependency notices. Test clean install, upgrade, removal and a recovery path that preserves user data. Keep default-browser registration opt-in.
2. Run the release matrix below on the distributed artifacts. Record exact GPUI, Rust binding, CEF and Chromium revisions. Recheck renderer sandboxing, isolation, profile separation, passkeys, extensions, desktop integration and accessibility after dependency changes.
3. Rehearse a Chromium security update from upstream release through rebuild, testing and distribution. Assign an owner to monitor upstream releases. Document a supported update window, how to notify users of blocked builds and how to disable an affected capability while a fix is pending.
4. Publish keyboard help, a first-run guide, Lua reference, CLI examples, data locations, retention policy, permission semantics, known compatibility gaps and recovery instructions. Explain how to export settings and remove browsing data.

**Done when** a fresh install and an upgrade from the beta pass the same human and automation journeys. An independent tester can reproduce the package, identify the engine version and recover after an interrupted upgrade. Publish only tested platform and feature combinations. A human-only preview remains available when automation is gated. It does not complete the full 1.0 specification.

### Release matrix

| Run | Required evidence |
| --- | --- |
| Every change | Rust checks and tests, state transitions under fake time, catalog completeness, policy outcomes, Lua validation, migrations and deletion. |
| Engine or UI changes | Local fixtures in an actual GPUI window, keyboard and pointer tests, render comparisons in both modes, narrow and wide tiles, dynamic scales, focus and crash recovery. |
| Each target and graphics change | Native Wayland on x86_64 and real Asahi aarch64 with 16 KiB pages. Exercise GPU buffers, popups, IME, Orca, hotplug, suspend, video, sandbox and subprocess cleanup. |
| Performance baseline | Record 20 cold and 20 warm starts, first usable page, p50/p95 input latency, dropped frames, idle CPU, and [parallel memory telemetry](memory.md#72-linux-telemetry-without-double-counting) (`smaps_rollup` PSS, cgroup v2, DRM `fdinfo`, zram). Run [benchmarks B1–B5](memory.md#73-benchmark-suite) across 1, 20, 50 and 100 tabs plus workers. Set regression budgets from measured results and hold unexplained regressions. |
| Each candidate | Publish named extension, passkey, media, CLI and isolation outcomes. Restore a real session after a forced exit, verify privacy exclusions and rehearse the update. |

### End-to-end acceptance run

Start with no config. Open a PR, pin the queue, preview a reference, open it beside the draft and switch theme mid-edit. Create a workspace sharing Main and one using Studio. Dock, detach, restart and verify the accounts. Find the PR with the palette. Run an owner workflow. Approve two isolated clients. Send one the PR description, take over the other, complete a synthetic private step and decline resume. Disconnect both, forget the visit, restart and check the palette, launcher, chip and history. Repeat on each supported target.

## Phase 13. After 1.0

Each experiment gets a separate go or stop decision. Ship it only if the workflow improves on the baseline, the relevant release tests pass and the new behavior is reversible.

| Follow-up | Entry condition and first experiment |
| --- | --- |
| Tab organization | Trial undoable manual archive and ordered group restore. Automatic archiving stays opt-in and protects pins, drafts and active tasks. Test saved pairs, floating external links, site routing and templates separately. |
| Projects and desktop | Test optional worktree discovery, suggested pins and a privacy-filtered overview provider against a stable desktop integration. |
| Automation | Extend the same catalog with recording, replay, tracing, network fixtures, richer extraction, media capture, clock and device emulation. Re-run the Playwright comparison for each addition. |
| Configuration and recall | Try config reload on save, explicit cross-workspace search, longer retention and opt-in local semantic indexing. Carry deletion and scope tests through every index. |
| Remote control | Keep remote T3 clients out of 1.0. Require a separate trust review, machine pairing, clear local consent and verified revocation on connection loss before any pilot. |
| Additional engines | Evaluate Servo, Ladybird or Firefox/Gecko in a disposable test profile when a maintainable desktop embedding exists. Reuse the [engine contract](plan.md#engine-modularity) and release fixtures. Publish capability gaps. Switching an engine must never transfer sign-ins, grants or pending forms. |
