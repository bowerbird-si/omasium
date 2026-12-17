# Omasium RAM management architecture and policy

16 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Phase 2](phase-2.md) · [Windows & splits](windows.md) · [Reader & Reading List](reader.md) · [Organization](organization.md) · [Configuration](configuration.md) · [CLI](cli.md) · [Decisions](decisions.md)

**Status · Proposed architecture beyond Phase 1.** Rust, GPUI `0.3.0`, `gpui_renderer_wgpu`, wgpu `31.0.1`, cef-rs `158.1.1+158.0.7` and Alloy windowless CEF `158.0.7` / Chromium `158.0.8127.108` on Omarchy with Hyprland and Wayland. Target Asahi ARM64 with 16 KiB pages and x86_64 with 4 KiB pages. The [lockfile](../Cargo.lock) and [runtime checks](../crates/omasium/src/bin/omasium-cef.rs) define the build. Proposed controls, numbers and experiments below are unshipped unless explicitly labeled measured.

**Objective.** Keep typing, switching tabs and taking over an external session responsive on a 16 GiB laptop during builds and agent work. Minimize the cost of *visited* background tabs and distinguish it from the much cheaper case of never loading them. Preserve the Chromium sandbox, Site Isolation, actual profile, drafts, media, transfers and grants. When safe reclamation runs out, exceed the soft budget and report why.

## 1. Decisions and evidence

### 1.1 What we measured

- [Phase 1](implementation.md#phase-1-verification) sampled the settled **whole 11-process tree** for one local journal in private Sway with software rendering. Converting KiB to MiB gives **552.0–569.2** on Asahi and **521.8–540.0** on x86_64, three launches each. The runner saw three renderer candidates including spares. It measured neither the marginal cost of a tab nor a release hardware baseline. Different machines, packages, caches and page sizes preclude attributing the difference to page size.
- [Phase 2](phase-2.md#asahi-experiment--2026-12-16) reached an accelerated callback on the M1 Pro. A 2× request still produced 800 × 600 pixels at device pixel ratio 1. Correct resolution, synchronization, import and presentation are separate gates. Never credit missing pixels as savings.
- [Linux observations](#41-host-and-ownership) establish available interfaces. No production worker limits, PSI triggers, reclaim writes or CEF lifecycle experiments were exercised in this review.

### 1.2 Ten decisions in implementation order

| Priority | Decision | Evidence needed before rollout |
| --- | --- | --- |
| 1 | Share one human engine host across tabs and windows, with distinct profile storage. | Compare one host with one per profile, including host loss and recovery. |
| 2 | Restore ordinary background tabs as metadata. | Show which tabs never loaded and count actual browser creations. |
| 3 | Bound frame ownership per presented view. | Prove release after GPU completion, including hidden windows and detach. |
| 4 | Hide unpresented views independently of keyboard focus. | Verify media continuity and fresh pixels on reveal. |
| 5 | Protect uncertain state and test reversible page freeze. | Require reliable wake with shared renderers and nested frames. |
| 6 | Hibernate only reloadable, explicitly eligible pages. | Demonstrate cancellation, privacy and safe restoration. |
| 7 | Budget profile services, caches and temporary storage. | Measure retained cost after the last visible page closes. |
| 8 | Keep Chromium process and cache defaults as the control. | Change one feature at a time and verify it took effect. |
| 9 | Give each external session its own supervised worker. | Prove the actual watched tab supports the [CLI contract](cli.md#automation-semantics). |
| 10 | Use Linux pressure to order bounded work. | Measure reclaimed bytes, refaults, input stalls and lost work together. |

These levers overlap. For example, a tab that never loads avoids both renderer and surface work. Attribute savings by paired whole-application runs. Do not sum estimates for independent switches.

### 1.3 Host, profile and failure boundaries

[Today’s transport](../crates/omasium/src/engine.rs) starts one helper per `Session`. [live.rs](../crates/omasium/src/bin/omasium-cef/live.rs) creates one browser with the global request context, addresses one browser ID, force-closes on EOF and quits the CEF loop on its first `OnBeforeClose`. [web.rs](../crates/omasium/src/web.rs) owns a single live view. A synchronous `Session::drop` can wait up to four seconds before killing the child. These are single-page assumptions.

Keep the [separate Phase 2 helper](plan.md#process-boundaries) for the first multi-tab design. This refines the [implementation plan’s one-desktop-process proposal](implementation.md#architecture-and-ownership). GPUI, core and broker stay in the desktop process. One human `omasium-cef` runs the browser-side CEF loop. Chromium manages its own GPU, utility, renderer and zygote processes. Omasium owns tab policy because the public API supplies no Chrome Memory Saver contract for this embedding.

- Route control independently of frames by host incarnation, context, tab, browser, document and operation generation. Count pending creations and popups. Closing one browser retires that entry only. Shut down the host explicitly after draining creations, closing all browsers, releasing CEF references and exiting the loop. Reap off the UI thread.
- Create one [request context](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_request_context.h) per actual human profile using settings and a unique absolute child `cache_path` under one single-writer `root_cache_path`. Use a fresh empty-path context per private session. Pass contexts explicitly. `CreateContext(other, handler)` shares storage and [equal nonempty paths can reuse a browser context](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/libcef/browser/request_context_impl.cc). Check `IsSharingWith`, effective paths, cookies, site data and popup inheritance. A workspace change never silently moves an account.
- CEF documents renderer separation for different request contexts in multiprocess mode. Contexts still share a browser process and failure domain. A host crash can lose **all live human documents**, including private and dirty ones. Invalidate handles, pending decisions, grants, images and AX trees, keep shell controls working, and offer bounded recovery of eligible ordinary URLs only. Disclose lost live state. Avoid restart loops. Compare a host per profile with a distinct root if failure containment warrants the extra startup, memory and shutdown work.
- A single tab may involve multiple renderers through out-of-process iframes (OOPIFs). A single renderer may serve several pages. Track affected browsers on exit and [unresponsive/responsive callbacks](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_request_handler.h). Keep the hang monitor. Offer wait and recovery with a warning about affected siblings. Never terminate a shared renderer to meet a tab budget.

## 2. Tiered tab lifecycle state machine

### 2.1 States and transitions

The proposed `omasium-core` policy consumes monotonic time, visibility, protection reasons and engine results. Keep observed state, desired state and pending operation separate. A pressure event can accelerate eligibility checks. It cannot grant permission to close a page.

| State | Browser and surface | Entry and exit |
| --- | --- | --- |
| T0 · Focused | Live, presented | Show, restore cadence and grant input only to the current page focus owner. |
| T1 · Visible, unfocused | Live, presented | Keep tiled siblings, visible preview parents and watched views painting. Test a lower cadence for static views. Focus in the rail alone never hides the page. |
| T2 · Hidden | Live, no new presentation | Clear focus, call `WasHidden(true)`, stop external ticks, retire owned slots safely. Background work can continue. |
| T3 · Frozen | Live, hidden | Request `Page.setWebLifecycleState` with `state="frozen"` only after T2 and eligibility checks. Preserve the live instance. Track confirmed command separately from observed suspension. |
| T4 · Hibernated | Closed, bounded restore record | Enter only after `OnBeforeClose` for the matching instance. Reopen by creating a new browser and document. |
| T5 · Cold | No browser this session | Session restore or a deliberately deferred open starts here. Instantiate on activation or an authorized operation requiring a live page. |

T0 and T1 exchange focus. Either can enter T2. Test T2 → T3 after **5 minutes continuously hidden**, and T2 or T3 → close candidate after **30 minutes total hidden** or above **16 live human browsers**. These are trial values. T5 never requires T4. Returning to a visible state resets the idle clock. Count pending creations and closing instances against admission until settled. Rank eligible victims by least recent use, keep recent switches warm and re-evaluate after each transition. Avoid bulk wake on workspace change or pressure recovery.

Serialize transitions per browser on the CEF UI thread. Invalidate stale intent on focus, navigation, new protection, move, renderer failure or revocation. A late successful freeze still needs a compensating resume if the tab became visible. When waking from T3, request `state="active"` **while still hidden**, then `WasHidden(false)`, restore scale, geometry and cadence, request a fresh view paint and restore focus if appropriate. Verify a current frame and input readiness before routing page input. A timeout leaves state uncertain. Reconcile or present recovery controls without automatic reload or repeated input. A shell shortcut must never wait for the renderer.

### 2.2 Protection rules

Evaluate at selection and immediately before dispatch. Include an activity revision in the command and reject stale revisions in the helper. Treat unknown or stale evidence as protected. A user rule can strengthen protections. No pressure level, cap or bulk command overrides them.

| Evidence | Freeze | Hibernate |
| --- | --- | --- |
| Visible anywhere, visibility unknown, preview source, detach in progress, `keep_awake` | Block | Block |
| Editing, dirty or uncertain draft, IME preedit, modal decision, pending navigation, upload, download, print or capture | Block | Block |
| Playing or recently active media, WebAudio, call, screen share, picture-in-picture, unresolved device or transport activity | Block | Block |
| Active automation grant on target, wait, loan, private hand-off, takeover, owner DevTools, active accessible interaction | Block | Block |
| Shared worker, lock, transaction or real-time dependency that could stall another tab | Block until resolved | Block until resolved |
| Pin or `freeze_only` rule | Eligible if otherwise safe | Block automatic close. Preserve pin home and current destination separately. |
| Private, nonreplayable or unrestorable page | Only if independently safe | Block |
| Qualified read-only page with fresh evidence and no blockers | Trial | Trial after §2.4 |

Keep automatic hibernation off for arbitrary sites. Start with known read-only fixtures, then explicit site opt-in subject to the same guards. A heuristic cannot prove that arbitrary JavaScript state is disposable. Show ineligibility and the number of protected tabs even when this leaves all tabs live.

### 2.3 Signals and blind spots

**Drafts.** Mark possible edits before dispatching typing, deletion, paste, drop, IME, accessibility edits, autofill or authorized form actions. Include pointer-driven editors and file selections in tests. [OnFocusedNodeChanged](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_render_process_handler.h) is a renderer callback with optional frame and node, and a callback-scoped snapshot. Send only a generation-tagged editable hint. The [renderer implementation](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/libcef/renderer/render_frame_observer.cc) looks up the top-frame browser and may return early. A missing hint cannot clear a mark.

An isolated-world check on an **active** document may add evidence from changed values including cleared fields, selections, checked state and open shadow roots. Establish coverage per target, frame and execution context. OOPIFs can need separate target sessions. Closed shadow roots, canvas editors, JS-only SPA models and other worlds can hide state. Never collect field contents for telemetry. Form submit, focus loss and same-document routing do not establish save success. Keep marks through failed submits and history traversal, including BFCache returns. Track actual replacements independently of URL equality. Do not depend on running JavaScript in a frozen page.

**Media.** [OnMediaAccessChange](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_display_handler.h) reports audio/video source access. `IsAudioMuted()` reports mute state. Neither establishes silence, capture type or absence of a WebRTC data channel. [CefAudioHandler](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_audio_handler.h) capture mutes normal playback when accepted. Declining cancels capture. Leave playback alone.

[Media.enable](https://github.com/chromium/chromium/blob/158.0.8127.108/third_party/blink/renderer/core/inspector/inspector_media_agent.cc) can replay cached player information on registration. Merge batched events by target, document and player, tolerate gaps, reset on detach and measure observer cost. Player events can miss WebAudio and non-player activity. PipeWire nodes can represent a shared service, a muted or suspended sink, a bridge or a different PID namespace. Missing permissions, reconnects and alternate audio backends defeat negative inference. Use positive signals plus a grace period, protect all plausible owners when attribution is ambiguous and keep uncertain calls awake. An isolated world cannot enumerate every existing peer connection, WebSocket, lock or IndexedDB transaction.

**Transfers and tools.** Track [download IDs](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_download_handler.h) from the first update, which may precede `OnBeforeDownload`, through a terminal result. Protect paused, blob-backed and JS-fed transfers too. `HasDevTools()` refers to an associated DevTools browser. Track internal protocol clients, broker operations, permission prompts and accessibility consumers separately.

### 2.4 Hibernation is a close and a new navigation

1. **Prepare.** If frozen, thaw while hidden and recheck all protections, including activity triggered by resume. Abort on uncertainty. Visit `GetNavigationEntries(visitor, false)`, copy permitted [entry fields](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_navigation_entry.h) inside the callback, bound count and bytes, and record cursor, actual profile, zoom and last scroll offset. Reject POST (`HasPostData`), unknown method, one-time URLs, blob/data documents, dependent opener relationships and flows requiring transient state. A GET alone is insufficient proof of safe replay.
2. **Prepare recovery before closing.** Use a versioned pending record for eligible ordinary sessions. Exclude private and sensitive state, loans, credentials, form values, grants and hand-offs. If filtering would change the destination, decline automatic hibernation. Separate restore data from the cleaned history index. Optional thumbnails stay in a profile-partitioned, memory-only LRU. Never capture private steps. Omit previews on uncertain sensitivity and invalidate on forget, lock or identity change.
3. **Close cooperatively.** Use [CloseBrowser(false)](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_browser.h). Cancel a background [before-unload dialog](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_jsdialog_handler.h) by completing its callback once with `Continue(false, "")`, returning true from the handler and protecting the tab. Absence of a prompt proves nothing about drafts. `CloseBrowser(true)` bypasses prompting and can still complete asynchronously. Reserve forced closure for explicit destructive teardown, never routine reclamation.
4. **Commit.** A close request may already be irreversible when focus returns. Serialize close and reopen, keep the old instance tracked until [OnBeforeClose](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_life_span_handler.h), and ignore late I/O for that generation. On cancellation abandon the pending record. On timeout or crash surface an uncertain outcome. Avoid duplicate browsers and automatic replay. Measure residual renderer and profile cost independently.
5. **Restore.** Show trusted chrome and optionally a clearly stale, noninteractive preview. Create the new browser in its actual profile or stop if unavailable. Confirm committed destination before applying zoom and best-effort top-level scroll after layout. Stop on user input, redirect mismatch or document change. Do not claim to restore large SPA state, session storage, subframe positions, JS heaps or Chromium’s native navigation controller. Prefer live Back/Forward. Offer older safe entries as explicit reloads, retain the cursor only on success and truncate forward entries on a new branch. Surface offline, expired and unsupported states.

### 2.5 Integration with splits, Reader Mode and tab organization

- **Bounded 2-pane splits ([windows.md](windows.md)).** Budget owned GPU swap slots per visible Chromium pane (at most 2 panes per window). While a split pair is visible, the focused pane holds `T0` and its sibling holds `T1` so neither hides or freezes while on screen. Switching away from the paired rail row transitions **both** panes to `T2` and later eligible `T3` together. Splitting a live web page beside native GPUI Reader Mode or a local Reading List `.md` file consumes only **1** Chromium GPU slot pool instead of 2.
- **Native GPUI Reader Mode and Reading List ([reader.md](reader.md)).** Entering Reader Mode (`Ctrl+Alt+R`) extracts the document AST into Rust, calls `WasHidden(true)` and retires the pane’s Chromium GPU slots immediately, and queues eligible non-protected backing tabs for `T3` freeze after `reader.freeze_tab_after_ms` (default 5 s). Opening an offline Reading List `.md` file renders purely in GPUI with zero Chromium renderers.
- **Pinned Folders, Quick Stash, Hover Previews and Tab Overview ([organization.md](organization.md)).** Unopened items in Pinned Folders and stashed folders remain `T5` Cold metadata until clicked. Collapsing a folder may optionally queue eligible non-protected children for freeze or hibernation (subject to §2.2–§2.4 guards). Hover previews and Tab Overview (`Ctrl+Shift+A`) reuse the bounded 16 MiB profile-partitioned encoded thumbnail LRU so browsing dozens of tabs never wakes a frozen or cold renderer; private windows and active private hand-offs always render masked cards with no thumbnail capture. The scoped `organize` grant exposes only tab/folder metadata and lifecycle states (`awake` / `frozen` / `cold`), never cookies, page DOM, form values, private windows or global host memory metrics.

## 3. CEF 158, graphics and retained memory

### 3.1 Engine controls and their limits

**OSR pacing.** The [browser host contract](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_browser.h) says hiding stops layout and `OnPaint`. The pinned [OSR view](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/libcef/browser/osr/render_widget_host_view_osr.cc) deactivates the [video consumer](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/libcef/browser/osr/video_consumer_osr.cc), which stops capture. Drain in-flight callbacks. Measure retained Viz/Skia pools, accelerated callbacks, animation, CPU and timer activity separately. `SetWindowlessFrameRate` caps requested paint cadence, minimum 1 fps, default 30. [Zero falls back to 30](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/libcef/browser/osr/osr_util.cc). `SendExternalBeginFrame()` requires [external_begin_frame_enabled at creation](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/internal/cef_types_linux.h). Test internal and external scheduling separately. Bootstrap the first frame and re-arm on reveal even if no previous frame callback is pending.

**Protocol discipline.** Retain `AddDevToolsMessageObserver` registration, submit `ExecuteDevToolsMethod` on the UI thread, correlate the returned nonzero ID with [OnDevToolsMethodResult](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_devtools_message_observer.h) and validate generation and success. Copy only needed fields within callbacks. Zero means submission failed. Detach drops pending results and subscriptions. Expire requests, reconcile current state and disable unreliable controls. Keep the protocol private to typed engine operations.

| Control | Pinned evidence and policy |
| --- | --- |
| `Page.setWebLifecycleState` | Chromium’s [page handler](https://github.com/chromium/chromium/blob/158.0.8127.108/content/browser/devtools/protocol/page_handler.cc#L2037-L2058) targets the active top-level document. `frozen` calls `WasHidden()` then `SetPageFrozen(true)`. `active` only clears the freeze. [SetPageFrozen](https://github.com/chromium/chromium/blob/158.0.8127.108/content/browser/web_contents/web_contents_impl.cc#L4448-L4456) expects a nonvisible page. Explicitly synchronize OSR visibility. A reply is no barrier for every renderer, worker or GPU allocation. |
| `Memory.forciblyPurgeJavaScriptMemory` | **Exclude from production.** The [inspector](https://github.com/chromium/chromium/blob/158.0.8127.108/third_party/blink/renderer/core/inspector/inspector_memory_agent.cc#L72-L91) traverses ordinary pages and local frames in the renderer. [Blink](https://github.com/chromium/chromium/blob/158.0.8127.108/third_party/blink/renderer/core/frame/local_frame.cc#L3196-L3202) signals context destruction, clears window proxies and stops loaders. This can destroy live script state even in a single-tab renderer. |
| `Memory.simulatePressureNotification` | The [protocol](https://github.com/chromium/chromium/blob/158.0.8127.108/third_party/blink/public/devtools_protocol/domains/Memory.pdl#L41-L45) describes all processes. The [handler](https://github.com/chromium/chromium/blob/158.0.8127.108/content/browser/devtools/protocol/memory_handler.cc#L93-L108) starts in the browser process. Test one `moderate` or `critical` signal per host in isolation. Never loop over targets. Keep disabled until downstream effects and input costs are known. |
| Native pressure | [Linux startup](https://github.com/chromium/chromium/blob/158.0.8127.108/chrome/browser/chrome_browser_main_linux.cc#L134-L144) can install a D-Bus evaluator behind [LinuxLowMemoryMonitor](https://github.com/chromium/chromium/blob/158.0.8127.108/chrome/common/chrome_features.cc#L1374-L1382), disabled in upstream defaults. Trace this CEF build with no injection first. Neither automatic coverage nor complete absence follows from running Linux. |
| Accessibility | `SetAccessibilityState(STATE_ENABLED)` computes the full tree for windowless CEF. Budget the bridge, updates and actual Orca action path from [Phase 2.7](phase-2.md#27-accessibility-and-recovery). Track screen reader and authorized inspection lifetimes separately. Never disable one when the other ends. `SetAxViewportCollapse` is marked experimental and truncates CDP views and dynamic updates. Exclude it from full-tree reads. |

### 3.2 Owned frames, Wayland and GPUI

The current software path sends full BGRA frames on the control stream. A one-message channel still permits a reader holding another allocation, socket buffering, a displayed `RenderImage`, CEF source, staging and GPU copies. A blocked write on the CEF UI thread would stall **every** tab in a shared host. Separate reliable control from bounded, replaceable frame notifications before multiplexing.

1. **Ownership.** Follow [Phase 2.3](phase-2.md#23-prove-buffer-ownership-outside-the-window). Reopen the borrowed [accelerated handle](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_render_handler.h) per callback. Establish producer readiness, copy into an owned GPU image and finish reading the source before return. Duplicating the fd or submitting GPU work alone gives no lifetime guarantee. The Linux callback has no explicit fence field. Fail the layout if safe synchronization cannot be demonstrated.
2. **Capacity.** Start with [three full-page slots per active view](phase-2.md#24-draw-the-owned-image-in-gpui), plus a separately bounded popup surface while needed. Reuse across sequential presentations only after retirement. Track free → copying → ready → in use → released. Keep at most one waiting ready frame per view. Skip when saturated, then request repaint. Retain the displayed slot until redraw references **and** GPU reads finish. Match host, view, document, geometry, surface kind, pool and sequence before sampling.
3. **Footprint.** At 3456 × 2160 BGRA8 the linear payload is 28.48 MiB, or **85.43 MiB for three slots** before CEF, swapchain, popup, compositor or staging. Two overlapping generations represent 170.86 MiB of linear payload. On Asahi the observed `0x0c00000000000002` is [Apple GPU tiled compressed](https://github.com/torvalds/linux/blob/v7.3/include/uapi/drm/drm_fourcc.h). Four-byte pixels use 64 × 64 tiles. The body and compression metadata share a plane. Stride is conventional. Neither stride × height, reported plane size nor a guessed compression ratio determines allocation or residency. Record Vulkan memory requirements, actual allocations, imports and driver counters separately. Check exact device, modifier, format and usage again on each Intel/AMD driver.
4. **GPUI budgets.** [WindowImageAtlasCache](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui/src/window.rs) tracks 64 MiB of inactive images per window by default. Its setter is test-only. Active texture groups, CPU images and other GPU resources lie outside that policy. `window.drop_image` requests removal subject to painted-frame references. Drop software images on replacement, hide and close. Avoid routing accelerated frames through the sprite atlas.
5. **Driver lifetime.** The [wgpu renderer](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_renderer_wgpu/src/wgpu_renderer.rs) requests maximum frame latency 2. Do not infer swapchain count. Its unconfigure path retains device, queue, atlas and pipelines. Count render targets, [upload staging](https://github.com/gfx-rs/wgpu/blob/v31.0.1/wgpu/src/api/queue.rs), pipeline objects, driver heaps and Mesa shader caches. The [atlas](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_renderer_wgpu/src/wgpu_atlas.rs) already uses submission completion and nonblocking polls. Arrange bounded completion processing for imported slots even after presentation stops. [Device::poll](https://github.com/gfx-rs/wgpu/blob/v31.0.1/wgpu/src/api/device.rs) advances cleanup and callbacks. It promises no RSS drop or eviction of live objects. Never wait for GPU idle on the GPUI input path.
6. **Visibility and moves.** Combine actual presentations across outputs, pinned and special workspaces, mirrors and Watch with [GPUI’s Wayland suspended state](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_platform_linux/src/linux/wayland/window.rs). Frame callbacks pace drawing. Silence alone cannot distinguish occlusion from idle content. Debounce transitions and reconcile after IPC loss or hotplug. On detach keep the same browser, profile, document and draft. Transfer input ownership once, advance geometry/pool generations and retire the old window’s references. Bound retiring pools, coalesce resizes and delay allocation when over budget. On device loss discard invalid handles and keep shell recovery available.

### 3.3 Renderer reuse, history and background services

- **Renderer sharing.** [Chromium desktop defaults](https://github.com/chromium/chromium/blob/158.0.8127.108/content/public/common/content_features.cc#L1069-L1101) already enable `ProcessPerSiteUpToMainFrameThreshold` with threshold **2**. [Embedder and URL checks](https://github.com/chromium/chromium/blob/158.0.8127.108/content/browser/renderer_host/render_frame_host_manager.cc#L449-L480) precede [memory, main-frame and DevTools checks](https://github.com/chromium/chromium/blob/158.0.8127.108/content/browser/renderer_host/render_process_host_impl.cc#L573-L623). Cached and prerendered main frames count. A threshold of 6 is an experiment, never a guaranteed packing factor. A later debugger attachment does not split existing siblings. [CEF’s protocol controller](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/libcef/browser/devtools/devtools_controller.cc) attaches an agent host on use. Test lifecycle and media instrumentation on and off. Freeze a page independently while measuring busy, paused and hung siblings.
- **Spares and BFCache.** Test `SpareRendererForSitePerProcess` independently of sharing. Confirm actual spare count and navigation cost. The [pinned BFCache implementation](https://github.com/chromium/chromium/blob/158.0.8127.108/content/browser/back_forward_cache/back_forward_cache_impl.cc) defines `BackForwardCacheSize` with `cache_size=6`, `foreground_cache_size=0` (no separate foreground limit there), and ordinary default lifetime **600 seconds**, with eligibility, policy and embedder overrides. Compare defaults against `--enable-features=BackForwardCacheSize:cache_size/2/foreground_cache_size/1,BackForwardCacheTimeToLiveControl:time_to_live_seconds/90` in a test launch. Verify actual restores, evictions, hit rate and latency. BFCache documents differ from deliberately frozen current pages.
- **After close.** Account separately for shared renderer processes, service worker registrations and event-driven restarts, SharedWorkers with surviving clients, extension service workers, offscreen documents or persistent background pages where supported, network/storage services, DevTools and downloads. Never infer process exit from `OnBeforeClose`. Measure after the last tab, last client, profile release and host exit. Test [extension compatibility](implementation.md#phase-3-compatibility-decisions) including blocker overhead and broken pages. Count actual OOPIFs and processes. A blocked frame need not save a renderer.

### 3.4 Storage, shell and cache budgets

[engine.rs](../crates/omasium/src/engine.rs) creates `/tmp/omasium-*` and redirects HOME, TMPDIR and XDG directories there. [The helper](../crates/omasium/src/bin/omasium-cef.rs) creates a nested temporary CEF root and log. It leaves the global `cache_path` empty. Under the [pinned settings](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/internal/cef_types.h) that selects in-memory profile caches while installation data can still reach the root. The fixture therefore gives no evidence about warm persistent HTTP caches.

On this host `/tmp` and `/dev/shm` are separate **tmpfs** mounts, each limited to about 7.6 GiB. Those limits reserve no RAM. Writes can consume memory and swap even when unmapped. `/home` is Btrfs. Probe mount type and available space at runtime. Measure tmpfs, open-unlinked files, memfd, log growth, HTTP/media caches, code cache, Cache Storage, site databases and Mesa/Chromium shader caches separately. Track allocated bytes and cgroup charges through normal exit and interrupted cleanup. A disk-cache switch cannot bound this whole set.

Use a durable single-writer per-installation root on suitable storage for ordinary profiles. Keep singleton socket paths short. Bound private scratch, reject over-quota writes safely and clean only owned, inactive roots after descendants exit. Never move ephemeral signed-in data into a persistent cache as a pressure workaround. `ClearHttpCache` deletes cache data and `CloseAllConnections` interrupts active traffic. Neither is a general memory trim.

Trial shell limits are 16 MiB **encoded** thumbnails total, 640 px maximum width with a height and decoded-byte limit, and 256 decoded 32 × 32 RGBA favicons (1 MiB pixel data). Bound decoder concurrency, live decoded previews, history strings and queued work separately. Measure SQLite page caches per connection, FTS workspaces, mappings, WAL and checkpoints. `cache_size` is advisory. Bound Lua allocations and execution time, release configuration VMs after validation where possible and keep script VMs scoped to their operation. Preserve [configuration reload semantics](configuration.md#configuration-model).

## 4. Linux pressure and cgroup v2

### 4.1 Host and ownership

Read-only snapshot on 2026-12-16. Recheck at launch. Systemd, delegation, PSI, swap, DRM visibility and mount layout vary independently.

| Observation | Consequence |
| --- | --- |
| Linux `7.3.0-11-1-ARCH`, `getconf PAGE_SIZE` = 16384, `MemTotal` = 15,948,800 KiB, systemd 262.2 | Use the runtime page size and effective ancestor limits. Test the other architecture independently. |
| Unified cgroup v2, `user@1000.service` reports `Delegate=yes` and `cpu memory pids`. The user’s `app.slice` exposes those controllers, `memory.low=0`, `memory.high=max`, `memory.max=max` and user-owned write-only `memory.reclaim`. | This delegates to the user manager. File modes do not establish that Omasium owns a subtree or that a given write will succeed. |
| `/proc/pressure/memory` has `some` and `full`. The user slice exposes `memory.pressure`. | Attempt registration at runtime. Degrade to sampled counters if unavailable. |
| `vm.swappiness=1`. The sole listed swap was `/dev/zram0`, priority 100, `lzo-rle`, capacity 8,165,785,600 bytes, backing device `none`. One sample already showed 3,321,840 KiB swap used. | Low swappiness still permits substantial swap. Capacity is logical. No fixed compression ratio follows. |
| Mesa and Vulkan `aurora` packages, DRM driver `aurora`. A readable client reported `drm-client-id` and `drm-{total,shared,resident}-system`. | Verify values on real Omasium workloads. Zero or missing counters cannot establish a zero-cost surface. |

Use [systemd transient units and delegation](https://systemd.io/CGROUP_DELEGATION/) through the user manager. Example hierarchy under its `app.slice` follows. Query each returned `ControlGroup` instead of constructing a UID path.

```text
app-omasium.slice
├── omasium-shell.scope                  GPUI, core and broker
├── omasium-human.scope                  shared human engine and descendants
└── app-omasium-agents.slice             aggregate worker budget
    ├── omasium-agent-<id>.scope         one confined session
    └── omasium-agent-<other>.scope      another confined session
```

Set `Slice=` explicitly and use manager properties such as `MemoryAccounting=`, `MemoryHigh=`, `MemoryMax=` and `MemorySwapMax=` on managed units. Place a launch stub before it forks Chromium, or let a transient service start the process. Verify descendant membership. Do not migrate individual renderers between tabs. If direct cgroup management is required, request `Delegate=memory` on a service or scope, verify the controller, move tasks to leaves, enable the controller in `cgroup.subtree_control` on the empty parent and operate only below the delegated boundary. Keep decisions and writable controls outside the confined worker.

- `memory.low` is best-effort hierarchical protection dependent on ancestor budgets. It cannot reserve responsiveness for an active tab inside a shared host. Leave the shell and human host without new hard limits initially.
- `memory.high` causes throttling and direct reclaim in the allocating workload. It can stall frame delivery, input and broker deadlines. Reserve room before starting work. Set worker limits from measured startup, capture and steady-state peaks including concurrency headroom. For admission, compare the measured peak increment of the proposed operation plus a safety margin with remaining capacity at the worker and each constrained ancestor. Reserve that increment across concurrent starts until startup settles. Account for swap separately.
- `memory.max` can lead to cgroup OOM. `memory.oom.group=1` groups eligible victims in a selected worker. It neither selects the guilty worker at an ancestor limit nor replaces supervision. Observe `memory.events.local` at each level, ancestor policy and systemd-oomd separately. Refuse excess starts before the aggregate limit. Report worker loss, revoke authority and verify cleanup. No cgroup guarantee covers unrelated global OOM.
- Without the manager or writable controls, keep human browser policy operational and report unavailable enforcement. Disable external launch if required confinement cannot be proven. Resource controls cannot enforce filesystem, desktop or browser permissions.

### 4.2 Pressure signals and ordered response

Use a background monitor. Express host headroom as `MemAvailable / MemTotal` and inspect constrained ancestors separately. [Linux 7.3 PSI](https://github.com/torvalds/linux/blob/v7.3/kernel/sched/psi.c#L1355-L1384) requires unprivileged trigger windows in multiples of **2 seconds**. Use one fresh nonblocking read/write fd per trigger and source, write the threshold and window in microseconds, then monitor `POLLPRI`. [Notifications are rate limited](https://docs.kernel.org/accounting/psi.html). Also sample cumulative `total` deltas against monotonic elapsed time, `MemAvailable`, limits, swap and event deltas. Reopen after unit recreation. The 10-second `avg10` average is a different signal.

| Tier | Trial global triggers, any one sufficient | Bounded response |
| --- | --- | --- |
| P0 · Normal | No escalation, recovered headroom | Normal timers, lazy creation. |
| P1 · Elevated | `some 140000 2000000` or available below 15% | Stop speculative work and new prewarms, trim disposable caches, freeze one eligible hidden view if enabled. |
| P2 · High | `some 300000 2000000`, `full 60000 2000000` or below 8% | Defer new workers, shed idle presentation and cache work, consider one eligible hibernation. |
| P3 · Critical | `full 200000 2000000` or below 4% | Stop new heavy work, continue safe eviction one victim at a time and surface unresolved pressure with protected reasons. |

Highest tier wins. Distinguish machine pressure from a worker hitting its own limit. Handle local stalls locally. In the trial require two samples for a headroom-only escalation except P3, reassess after each action and allow at most one expensive action per two-second window. Step down one tier after 30 seconds below its thresholds with three percentage points of headroom hysteresis. Reset baselines after suspend. Skip optional experiments during acute stalls. Never clear HTTP caches, terminate a human renderer, or relax protections to meet a percentage.

### 4.3 Optional proactive reclaim

Disabled initially. [Linux 7.3 memory.reclaim](https://github.com/torvalds/linux/blob/v7.3/mm/memcontrol.c#L5073-L5084) passes the write to [user_proactive_reclaim](https://github.com/torvalds/linux/blob/v7.3/mm/vmscan.c). An example **single write payload** is `33554432 swappiness=200` (32 MiB). Size comes first, then space-separated key/value tokens. The parser divides by page size. Numeric 0–200 sets reclaim preference. `swappiness=max` specifically requests anonymous-only reclaim. Neither selects a swap device, identifies cold tabs or guarantees bytes freed.

1. In a disposable, delegated **worker leaf** only, verify the whole session is eligible and quiescent. Never target a mixed human host, `app.slice`, sibling or ancestor. Check active swap devices and priorities, zram backing/writeback, logical space, physical memory use, effective swap limits and current PSI. Skip if disk fallback is possible, the topology is unknown or headroom is low.
2. Run one bounded request off all UI, CEF and dispatch threads. The write can block and [over- or under-reclaim](https://docs.kernel.org/admin-guide/cgroup-v2.html). `EAGAIN` can follow partial progress. Re-sample instead of retrying blindly. Disable on access or syntax errors. Cancel queued work on wake, with no assumption that an in-flight write is interruptible by the broker.
3. Compare against doing nothing. Count swap-ins, major faults, workingset refaults, compression CPU, stalls and p95 wake. Stop on regressions. Compare `lzo-rle` with `zstd` only on independently provisioned test systems using identical data. Greater density may cost CPU and latency. Never reconfigure user swap, global swappiness or compression. Avoid KSM, new capabilities and remote page-out.

## 5. External worker efficiency

### 5.1 Preserve the actual automation target

Each [external session](plan.md#default-contract-for-external-agents) owns one OS-confined engine tree, unique disposable root, fresh nonpersistent context and no human directories or extensions. The Chromium sandbox, network/file/desktop boundaries and trusted prompt surface remain mandatory. Avoid shared live worker pools. Start on authorized demand and reuse only inside that session. Compare cold startup with warm shared read-only file cache. A speculative unused worker would need measured latency benefit, an admission budget, a short expiry and proof it never served another client.

- **Graphics.** Compare normal OSR with a separately launched software configuration. In today’s launcher, absence of `WAYLAND_DISPLAY` adds `--ozone-platform=headless --disable-gpu`. `--disable-gpu` or `--disable-gpu-compositing` does not prove process removal, low CPU, WebGL support or zero device access. The packaged SwiftShader files prove only presence. [Chromium deprecates automatic software WebGL fallback](https://github.com/chromium/chromium/blob/158.0.8127.108/docs/gpu/swiftshader.md). Never enable unsafe fallback for untrusted sites. Verify video, canvas, WebGL and screenshots on each backend. Report unsupported capabilities. A different launch configuration cannot be assumed to preserve a live document.
- **Unwatched work.** Hidden rendering can change page visibility, animation, timing, layout-dependent waits and capture. Acquire a temporary activity lease before authorized operations requiring progress. Restore the actual view and cadence, wait for current geometry, stable targets and fresh pixels, then release on completion or cancellation. Keep human focus separate. Watch must be inert. Do not substitute a different browser or replay submissions.
- **Parity.** Run the [Playwright comparison](cli.md#playwright-as-the-benchmark) on the same fixtures, including role/name, frame targeting, actionability, rerenders, waits armed before triggers, popups, downloads, screenshots, PDF, cancellation and scoped development evaluation. Validate grants at dispatch and delivery. A wake consumes the existing deadline. Return stale target, timeout, unsupported, suspended or disconnected distinctly. No raw CDP endpoint.
- **Bound retained data.** Limit concurrent captures, pixel area, AX snapshots, event queues, traces and artifacts. Stream with backpressure, signal overflow and release on cancellation. Test spare/BFCache changes independently of graphics. Avoid blanket feature suppression and V8 heap caps that break heavy pages or shift work into GC.

### 5.2 Idle, suspended and signed-in sessions

| Event | Policy |
| --- | --- |
| Short CLI invocation exits | Preserve the owning connection and its scoped browser. Do not equate time between commands with inactivity during a wait, grant, transfer or stream. |
| Unwatched and truly idle | Release presentation resources. Trial freeze after 120 seconds only if every target is eligible. Optional reclaim requires §4.3. Wake before dispatch and revalidate the document. |
| Prolonged idle | At 900 seconds consider access suspension under explicit session policy. Suspension stops dispatch and delivery. A live suspended worker still consumes memory. Never destroy state under a promise of transparent resume. |
| Takeover or private step | Stop outside commands, streams, reads, captures and indexing before human input. Clear pending outputs. Use a suspend-aware broker clock for grant and prompt deadlines. Recheck before any work on resume. No thumbnails, pooling or hibernation. Decline an unanswered private prompt after five minutes. |
| Explicit signed-in resume | Revoke previous action rights. Restrict reads to the confirmed account and destination for at most ten minutes or session end. Destroy the signed-in worker when this grant ends, including revocation. No queued action replays. |
| Disconnect, expiry, owning connection loss or crash | Revoke immediately, cancel pending operations and loans, close only that session, drain or reap its tree, then remove owned storage. Check descendants and open resources. Do not stop the external agent. |

A live loan protects its source document for at most ten minutes. End the loan on replacement, ambiguity, navigation, timeout, revocation or receiver loss. A send-once selection requires no continuing page lease. Neither permits capture of the source page.

## 6. User controls and configuration

In the rail distinguish sleeping live pages from reload-required tabs using accessible labels. Tab Details (`Ctrl+Shift+.`) shows state, last transition, blockers and **Keep awake**, **Wake** or **Hibernate** when applicable. Use the existing palette for bulk actions. Show shared process costs as shared. An owner-only memory overview can expose accounting coverage, pressure, worker budgets and skipped reasons without page contents. External callers receive only authorized session-local data.

Proposed [Lua settings](configuration.md) follow. These values describe a trial, subject to runtime capability checks and §8 gates. Missing fields inherit defaults. Use `false` to disable a timer because Lua `nil` removes its key. Validate durations, ranges, modes and site overrides before atomic reload. No reload immediately closes tabs.

```lua
return {
  version = 1,
  memory = {
    lazy_session_restore = true,
    freeze_after_sec = 300,
    hibernate_after_sec = false,
    max_live_tabs = 16,             -- soft admission target
    protect_pinned = "freeze_only",
    psi_reclaim = true,             -- pressure policy, no synthetic CDP signal
    zram_proactive_reclaim = false,
    agents = { idle_freeze_sec = 120, idle_suspend_sec = 900 },
  },
  sites = {
    ["github.com"] = { passthrough = { "Ctrl+K" }, memory = "freeze_only" },
    ["meet.google.com"] = { memory = "keep_awake" },
  },
}
```

Register controls in the [shared action catalog](cli.md#one-command-three-ways-to-work). Example owner calls follow. Report accepted, completed, skipped and failed targets individually with reasons and pending decision IDs. No force flag bypasses protection or confirms a human decision.

```sh
omasium memory --json
omasium memory workers --json
omasium call tab.freeze --tab t12
omasium call tab.hibernate --tab t12
omasium call tab.wake --tab t12
omasium call tab.keep_awake --tab t12 --mode freeze_only
omasium call workspace.hibernate --workspace Reading
```

## 7. Budgets and measurement

### 7.1 Quantitative hypotheses

Use **summed process-tree PSS in MiB** as one reproducible comparison, with the separate measurements in §7.2 mandatory. The following are **stretch hypotheses for local fixtures**, carried forward to make the cost assumptions falsifiable. They are neither measured release footprints nor estimates of total physical RAM. A lower PSS obtained by moving pages into swap, tmpfs or GPU buffers does not by itself pass.

| Controlled scenario | Asahi PSS trial ceiling | x86_64 PSS trial ceiling | Required interpretation |
| --- | ---: | ---: | --- |
| 1 presented journal | 440 | 400 | About 20% and 24% below the respective Phase 1 medians. Reproduce software first, then establish new native-resolution hardware baselines. |
| 20 visited, 1 T0 + 4 T2 + 10 T3 + 5 T4 | 1,150 | 1,000 | Asahi leaves 710 MiB over the one-page target, about 51 MiB per additional live page before restore records. Measure if achievable. |
| 50 visited, 1 T0 + 3 T2 + 12 T3 + 34 T4 | 1,350 | 1,180 | Compare the same 16 live documents across both scaling rows. |
| 100 visited, same live set + 84 T4 | 1,450 | 1,280 | At most 100 MiB additional PSS for 50 more closed records. Also check peak while loading and eventual retained services. |
| 20 visited plus 2 active workers | 1,650 | 1,450 | Implies paired increments of 250 and 225 MiB per worker on average at the preceding 20-tab ceilings. Measure first and second separately. |
| Same with 2 quiescent workers | 1,350 | 1,180 | Implies 100 and 90 MiB respectively. Compare hidden, frozen and reclaimed with and without swap. Include the wake penalty. |

Run these prescribed distributions on eligible fixtures only. Also run the same workloads under real policy, all-live and lazy restore controls. Publish the **actual** T0–T5 counts, protected reasons and elapsed time. Never discard the dirty fixture to hit a row. A 16-live cap is not guaranteed. Compare identical page sets and use paired deltas, not the difference between two ceilings as a measured saving.

Pressure success requires responsive input, no policy-induced state loss and improved stalls or headroom against a control. Report achieved reclaim at 2, 10 and 60 seconds and cost on reuse. There is no universal emergency RAM floor. Establish release thresholds per architecture, scale, backend and workload from repeatable baselines, with explicit latency and fidelity gates. Hold unexplained regressions even below a trial ceiling.

### 7.2 Linux telemetry without double counting

| View | Collection and limits |
| --- | --- |
| Process mappings | Enumerate all descendants including zygotes and utilities. Pair PID with start time, retry races and report unreadable/exited processes and coverage. Sum `/proc/<pid>/smaps_rollup` `Pss` once. Show `Pss_Anon`, `Pss_File`, `Pss_Shmem`, private dirty and `SwapPss` separately. Shared mappings can change PSS when another worker starts. Unmapped cache and some device allocations are absent. |
| Cgroup charges | Record `memory.current`, `memory.peak` where available, `memory.swap.current`, `memory.stat`, `memory.events` and `memory.pressure` by unit. Use one aggregate or disjoint leaves. Parents include descendants, `file` includes `shmem`, and `kernel` includes slab. Shared pages may be charged to another group. Track `pgmajfault` and `workingset_refault_*` deltas. |
| GPU | Parse [DRM fdinfo](https://docs.kernel.org/gpu/drm-usage-stats.html) across processes. Deduplicate duplicate fds by driver, device (`drm-pdev` where supplied) and client ID per sample. Flag unresolved identity. Normalize bytes, KiB and MiB. Keep total requested, shared, resident, active and purgeable per region distinct. Discover driver names and regions, including system/GTT and local/VRAM. Do not count deprecated amdgpu aliases twice. |
| Owned resources | Count unique pool allocations, bytes, descriptors, imports, last submission, pending release and high-water marks by generation. Distinguish borrowed CEF pools and external compositor clients. Validate return to steady state after fences and after closing the last view. |
| Host and swap | Record `MemAvailable`, global and local PSI, swap-in/out deltas, device priorities, mounts and [zram mm_stat](https://docs.kernel.org/admin-guide/blockdev/zram.html). `orig_data_size` is logical data, `compr_data_size` compressed payload and `mem_used_total` allocated memory including overhead. Use device-wide deltas with an idle control. Never assign global compression ratios to an individual tab. |

A DMA-BUF may appear under several distinct DRM clients and in CPU mappings. Shared bytes are not a measured overlap with resident bytes. `Pss_Shmem` also includes unrelated memory. Neither adding DRM residency to PSS nor taking the larger of shmem and DRM reconstructs physical use. Report parallel measurements and unexplained deltas. Separate dedicated VRAM from system RAM. Mark missing data **unavailable**. Sample expensive mapping walks outside timed input paths and compare instrumented and uninstrumented runs.

### 7.3 Benchmark suite

Extend [live-smoke](../scripts/live-smoke) and the [release matrix](implementation.md#release-matrix) using synthetic data and a controlled local origin set. Record fixture revision, lockfile hash, build mode, exact flags, driver, GPU, OS, effective page size, output scale, pixel extent, cache state, limits and trial order. Use private Sway as a software control and physical Wayland on both targets at 1×, 1.25× and 2×. Separate fresh profile from cold filesystem cache. Do not flush system caches. Interleave variants and publish run counts, raw samples, medians, tails and failures.

| ID | Workload | Acceptance evidence |
| --- | --- | --- |
| B1 | 20 cold and 20 warm starts per release configuration, then one stationary and one scrolling journal. | Time shell readiness, usable page, first correct paint and presentation separately. Record peak and settled memory, CPU and dropped frames. |
| B2 | 8 same-site PRs, 4 distinct-site docs, 4 SPAs including a dirty form, 2 canvas/media and 2 timer pages. Sample after load, 6 and 35 minutes. | Separate policy from forced eligible distributions. Run at least 100 switches per transition. Trial p95 to usable input below 100 ms for T3 and 1 s for local T4. Report failed wakes, network-dependent loads and first fresh presentation separately. |
| B3 | 50 then 100 visited pages, repeat with never-loaded background records. Repeat close/reopen, resize, popup, monitor move and detach 100 times after warm-up. | Show peaks, plateau, final retained bytes, retired pools, fds and process counts. Investigate monotonic growth even within budget. |
| B4 | Add 1, 2 and 3 workers stepwise. Include concurrent capture, waits, takeover, private step and disconnect. | Measure aggregate and marginal cost. In an isolated test environment distinguish leaf OOM, aggregate admission refusal and host failure. Confirm unaffected sessions, revocation and cleanup. |
| B5 | Replay synthetic PSI events into a fake clock, then separately apply bounded real pressure on a disposable test host. Include no swap, zram, mixed swap, denied delegation and recovery. | Compare policy off/on with identical workload. Record p50/p95 input, audio gaps, memory events, refaults, wake storms and lost actions. Synthetic events establish ordering only. |

## 8. Experiments and rollout

### 8.1 Experiments required before changing defaults

Keep the packaged sandbox and identical fixtures. Vary one factor at a time, then repeat important interactions. Record **pass**, **fail**, **unsupported** or **untested** for each observation. The current [local-only helper](../crates/omasium/src/bin/omasium-cef/live.rs) restricts navigation and has one view. Build multi-view, multi-origin and broker fixtures as separate test capabilities before claiming coverage. No public debugging endpoint or persistent user profile is required.

| ID | Probe and control | Decision |
| --- | --- | --- |
| E1 · Lifecycle | Compare shown, hidden, hidden + freeze, then thaw and reveal. Track lifecycle events, timers, rAF, OOPIFs, JS sentinel, document identity, input, WebSockets and first correct frame. Race navigation, detach and rapid reveal with replies. | Keep hide-only if results are ambiguous, sibling progress fails or recovery needs reload. Never add forced V8 purge. |
| E2 · Pressure | Observe baseline native events and trace one simulated level per fresh host. Compare browser, GPU, unrelated same-host renderers and a separate worker. Measure cache refill and input cost. | A PSS change alone cannot establish notification scope. Leave simulation disabled without independent trace evidence and net benefit. |
| E3 · Process model | Ten same-site pages, cross-site controls, popups and two profiles. Compare defaults, threshold 6 and spare policy separately. Repeat with no CDP, internal Media/lifecycle commands and owner DevTools before/after navigation. Hang or crash a synthetic sibling. | Retain defaults if reuse is ineffective, increases correlated failure or harms tail latency. Verify sandbox and site boundaries in every run. |
| E4 · Surfaces | Show five true-resolution accelerated views, hide four, measure immediately and at 2, 10 and 60 seconds. Compare internal/external frame pacing, resize, off-workspace, disabled callbacks, hotplug and device loss. Hold a signature through 1,000 later paints per Phase 2. | Separate Omasium release from CEF and driver retention. Reject stale pixels, unsafe reuse or growth. Avoid fake 1 × 1 resizes that mutate page layout. |
| E5 · Worker floor | Compare fresh and repeat launch, default and software paths, active vs hidden, Watch and takeover. Run §5.1 parity and sandbox checks. Include startup and concurrent full-size capture peaks. | Set admission and limits only after measuring startup, latency and viable sites. Surface unsupported operations. |
| E6 · Reclaim | Disposable delegated leaf, no-write control vs one 32 MiB request, default preference vs `swappiness=200`. Measure write duration, errors, global zram and local swap deltas, refaults and next-command latency. | Keep off on poor returns, stalls, uncertain attribution or inaccessible controls. Never extrapolate to individual human tabs. |
| E7 · State safety | Cross-origin editable frame, open/closed shadow DOM, contenteditable, SPA-only draft, failed save, IME, before-unload with and without user interaction, POST, redirect and offline wake. Race grant, close and focus. | Require every uncertain case to stay protected. Verify retained pin, actual account and no sensitive restore data. |
| E8 · Media and transfers | HTML media, WebAudio, muted video, RTC data-only and calls, screen capture, audio-service restart, PipeWire loss, blob download and upload. Repeat across shared processes and hidden workspaces. | Block automation of lifecycle transitions where signals miss activity or hiding breaks continuity. |
| E9 · Retention | Compare clean and populated profiles, tmpfs and disk-backed disposable fixtures, cache warm-up, service/shared workers, extension background activity and blocker on/off. Close last clients and inspect residuals after host exit. | Attribute profile floor, storage growth and cleanup separately. Verify no private or signed-in artifacts are restored. |
| E10 · Failure boundaries | Shared host vs one host per profile. Exercise multi-window detach, host disconnect, partial closes, repeated startup failure and simultaneous isolated sessions. | Require shell survival, no cross-profile fallback, bounded restarts and explicit loss reporting. |
| E11 · History and accessibility | Compare stock, bounded and disabled BFCache with back/forward fixtures, `pageshow.persisted`, cached drafts, CDP and Orca active independently and together. | Change cache settings only with actual hit-rate and memory evidence. Require accessible actions after wake, back and crash recovery. |

### 8.2 Delivery gates

- **[Phases 2–3](implementation.md#phase-2-wayland-composition-and-input)** — prove resolution, frame lifetime, input, accessibility and separate worker display first. Establish B1 and run E1–E5 where the harness permits.
- **[Phases 4–5](implementation.md#phase-4-browser-state-and-actions)** — implement the fake-clock policy, multiplexed host, typed actions, bounded session records and lazy creation. Test E7–E11 before any automatic close. Keep unproven transitions disabled.
- **[Phases 6–8](implementation.md#phase-6-omarchy-desktop)** — integrate actual visibility and moves, profile ownership, pressure observation and B2–B3/B5. Test E6 only in an isolated worker harness.
- **[Phases 9–11](implementation.md#phase-9-programmable-browser)** — gate broker leases, budget admission, worker cleanup, loans and private steps on CLI parity, E5–E10 and B4. Keep external access disabled on isolation failure.
- **[Phase 12](implementation.md#phase-12-release-and-maintenance)** — publish per-target results, unsupported cases, thresholds and rollback settings. Re-run affected probes on CEF, GPUI, kernel or graphics changes.

### 8.3 Rollback boundaries and explicit anti-patterns

Disable experiments independently and resume live frozen documents before retiring their controller. Never trade away renderer sandboxing, Site Isolation, prompt integrity or accessible control for a lower process count. If a capability needs a permanent engine fork, record the missing contract and revisit the [embedding decision](phase-2.md#acceptance-and-decisions).

| Anti-pattern | Why it fails or harms security/UX | Omasium’s rule |
| --- | --- | --- |
| `Memory.forciblyPurgeJavaScriptMemory` | In Chromium `158.0.8127.108` (`inspector_memory_agent.cc` → `local_frame.cc`), destroys V8 script contexts, clears window proxies and stops loaders across local frames in the renderer — breaking live SPA state even in single-tab renderers. | **Excluded from production.** |
| `CloseBrowser(true)` for routine hibernation | Bypasses `beforeunload` checks silently while still closing asynchronously. | Use cooperative `CloseBrowser(false)` + cancel background `OnBeforeUnloadDialog` via `Continue(false, "")` and protect the tab; reserve forced close for destructive teardown. |
| `CefAudioHandler` for audio detection | Accepting capture mutes Chromium’s normal speaker playback; declining suppresses stream callbacks. | Leave playback untouched; combine CDP `Media` events, `OnMediaAccessChange` and positive PipeWire signals with grace periods. |
| `--single-process`, `--in-process-gpu`, disabling Site Isolation or low `--renderer-process-limit` | Breaks cross-site Spectre/UXSS boundaries or collapses GPU/browser failure domains. | Keep full sandbox & Site Isolation; evaluate same-site sharing (`ProcessPerSiteUpToMainFrameThreshold`) and T2–T5 lifecycle instead. |
| Global V8 `--js-flags=--optimize-for-size` on human tabs | Curbs TurboFan JIT optimizations, raises GC frequency and hurts desktop interactivity and battery life. | Keep default desktop V8 tuning on human tabs; only test narrowed worker flags independently under E5. |
| KSM (`PR_SET_MEMORY_MERGE`) | Cross-origin page deduplication enables timing side channels (*Dedup Est Machina*) and burns `ksmd` CPU; read-only binaries and `.pak` files are already page-cache shared. | Keep KSM disabled. |
| Granting `CAP_SYS_NICE` for remote `process_madvise(MADV_PAGEOUT)` | Unnecessary privilege escalation on a browser binary; breaks across user-namespaced sandboxes. | If proactive reclaim is ever enabled after E6, use unprivileged cgroup v2 `memory.reclaim` inside a delegated disposable worker leaf. |
| Fake `1 × 1` hidden-tab resizes | Mutates CSS viewport, responsive breakpoints and `IntersectionObserver` state. | Rely on `WasHidden(true)`, proper GPU slot retirement and E4 measurement. |
| Always-on `SetAccessibilityState(STATE_ENABLED)` | Computes and serializes full AX trees on every DOM mutation across every tab. | Gate strictly on active screen reader (Orca/AT-SPI) or explicit authorized inspection lifetimes. |
| Custom CEF/Chromium C++ patchset | Multi-hour dual-arch rebuilds stall rapid Chromium security updates. | Stay on stock upstream CEF + Rust core + Linux control plane. |

## 9. Comparison with popular desktop browsers

Because Omasium embeds Chromium `158` through Alloy windowless CEF inside a native Rust/GPUI shell on Linux/Wayland, its RAM behavior has clear structural strengths and honest structural limits compared to mainstream browsers:

| Browser (Engine) | Baseline & shell cost | Background tab strategy | Linux / desktop integration | Honest comparison with Omasium |
| --- | --- | --- | --- | --- |
| **Google Chrome** (Chromium) | Medium–high (Chrome UI, extensions, sync, services, BFCache=6, spares) | Mature upstream `PerformanceManager` Memory Saver (proactive & urgent **in-place `WebContents::Discard`** preserving native `NavigationController` + form heuristics) | No active default desktop-Linux `MemoryPressureMonitor`; no Hyprland off-workspace GPU eviction; no per-agent cgroup containment | **Chrome wins** on native in-place discard fidelity (`NavigationController` restoration without closing/reopening) and years of real-world discard telemetry. **Omasium wins** on Linux PSI responsiveness, Hyprland off-workspace GPU eviction, native Rust/GPUI shell + Reader Mode, cold Pinned Folders/thumbnails, and cgroup-contained external agent workers. |
| **Microsoft Edge** (Chromium) | Similar Chromium floor; extra browser features/sidebar overhead | **Sleeping Tabs** (freezes background renderers early for ~99% CPU drop + high RAM reduction via OS paging with instant zero-reload wake) + Efficiency Mode | Windows-centric memory/efficiency tuning; Linux lags Windows in OS integration | **Edge proved the T3-before-T4 model** Omasium adopts (freeze early, wake instantaneously, discard rarely). Omasium pairs that same freeze-first model with Linux PSI, cgroup v2 scopes, Hyprland workspace visibility, and zero sidebar/AI-bloat overhead. |
| **Brave** (Chromium) | Similar Chromium floor; slightly leaner after stripping Google services | Upstream Chromium Memory Saver + built-in **Shields** (ad/tracker blocking eliminates cross-origin ad OOPIF renderers on commercial sites) | Standard desktop Linux Chromium | **Brave’s Shields** deliver a huge indirect RAM dividend on ad-heavy sites (fewer cross-origin OOPIFs). Omasium targets the same dividend via Phase 3/8 `uBlock Origin Lite` verification while adding Rust-owned cold folders, GPUI Reader Mode, and Linux PSI/cgroup control. |
| **Vivaldi** (Chromium + JS/React UI) | Higher UI baseline (HTML/CSS/JS shell inside Chromium) | Strong power-user manual **Tab / Stack / Workspace Hibernation** + upstream Memory Saver | Standard Linux Chromium | **Vivaldi wins** today on shipped manual hibernation UX. **Omasium matches** workspace/folder/bulk hibernation via CLI, palette and Lua while avoiding a web-tech browser chrome layer (GPUI shell + zero-Chromium Reading List). |
| **Firefox / Zen** (Gecko) | Often lower initial footprint on few tabs; **Fission** (site isolation) narrows the gap on heavy multi-origin sites; Zen’s translucent/custom UI adds WebRender memory | Reactive `browser.tabs.unloadOnLowMemory` (`about:unloads`); Zen removed built-in time-based sleeping in favor of extensions or `about:config` | Mature Linux support, but no native Hyprland workspace GPU slot eviction or cgroup-isolated CLI agent workers | **Firefox/Gecko** can stay leaner on modest tab counts without Chromium’s GPU/service overhead, and exposes `about:unloads` / `about:processes`. **Omasium wins** on proactive freeze-before-unload, zero-RAM cold folders/Reader Mode, and isolated agent containment (while keeping full Chromium web compatibility). |
| **Arc / Dia** (Chromium) | High (Chromium + heavy multi-Space / multi-profile / AI sidecar state) | Aggressive Chromium Memory Saver + Arc’s controversial auto-archive (timed tab removal); Dia struggles with multi-profile background bloat | macOS/Windows focus; no Linux native Wayland/Hyprland architecture | **Omasium deliberately fixes Arc’s two pain points:** manual-by-default cleanup (no surprise auto-archive) because cold folders/tabs cost ~4 KiB, and strict per-tab protection against silently discarding unsaved drafts or active workflows. |
| **Safari / Orion** (WebKit) | **Lowest 1–10 tab floor** on Apple Silicon (tight macOS OS/WebKit integration, shared system frameworks) | WebKit page cache + macOS jetsam/memory-compressor pressure; limited manual proactive sleeping (Orion extension compatibility layers can leak over long sessions) | macOS/iOS only — not available on Linux/Asahi | **WebKit on macOS remains the floor to beat** for 1–5 tabs because Chromium carries heavier fixed multi-process infrastructure (~400–440 MiB vs WebKit’s leaner base). **At 20–100+ tabs on Linux**, Omasium’s cold folders, lazy restore, T3 freezing, GPUI Reader Mode, and cgroup/PSI discipline can match or beat everyday multi-tab RAM footprints while remaining fully sandboxed on Linux/Asahi. |

### Where Omasium can genuinely lead — and where it must stay honest

- **Where Omasium can be best-in-class among Chromium browsers on Linux:**
  1. **20–100+ tab scaling:** Lazy `T5` Cold restore, zero-RAM Pinned Folders, Quick Stash, and bounded 16 MiB thumbnail LRU for Hover Previews & Tab Overview keep unopened/stashed tabs at ~4 KiB instead of live renderers.
  2. **Linux/Hyprland awareness:** Off-workspace GPU slot retirement, Linux PSI-driven escalation (`2 s` kernel windows instead of missing upstream Linux pressure hooks), and systemd cgroup v2 worker isolation (`app-omasium-agents.slice`) so coding agents and `cargo build` coexist on 16 GiB laptops.
  3. **Reading & Markdown workflows:** Native GPUI Reader Mode freezes the backing Chromium view and retires its GPU slots; local Reading List `.md` files use **0 Chromium renderers**.
  4. **Zero silent trust violations:** Protection-first policy (drafts, audio, WebRTC, downloads, pins, loans, active CLI grants) with automatic hibernation off by default until proven on real workloads.
- **Where Omasium has structural disadvantages to mitigate honestly:**
  1. **Fixed 1-tab Chromium floor:** Hosting CEF/Chromium processes plus Phase 2’s owned GPU swap slots (85.43 MiB linear for 3 full-res 2× slots on Asahi) means Omasium will **not** beat a minimal native WebKit browser on a single blank tab.
  2. **Alloy CEF hibernation vs Chrome’s in-place discard:** Without a Chromium fork, hibernating in CEF means cooperative `CloseBrowser(false)` + reopening a new `CefBrowser`, so Omasium relies on Rust’s logical navigation stack and best-effort scroll restore rather than Chromium’s internal `NavigationController` discard state. That makes **reliable T3 Freezing (E1)** and **conservative eligibility (E7)** essential.
  3. **Everything hinges on E1–E11:** Until the empirical probes in §8.1 run on CEF `158.0.7` on both Asahi 16 KiB and x86_64 4 KiB, these are architecture targets and falsifiable hypotheses — never claimed benchmark wins.
