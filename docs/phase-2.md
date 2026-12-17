# Phase 2 · A sharp, interactive page on Wayland

[Implementation plan](implementation.md#phase-2-wayland-composition-and-input) · [Phase 1 results](implementation.md#phase-1-verification) · [Product decisions](decisions.md#rust-and-the-shell)

**Start with two independent tests.** Can Chromium produce the right number of pixels for the window? Can Omasium safely show a GPU frame after Chromium reuses its buffer? The first test determines text clarity. The second determines whether scrolling and video can run without copying every pixel through the CPU. Passing either one says little about the other.

The user-visible target is one working window. Read a long article, open the palette over a playing video, dismiss it, pick an option from a web form, type with an input method and move the window to another display. The page stays sharp, the pointer hits what it points at, and focus returns to the same field. A screen reader can make the same trip. The rail, palette and dialog can be small GPUI test controls until [Phase 5](implementation.md#phase-5-browsing-alpha).

## What we know

### Asahi experiment · 2026-12-16

A temporary build of the [Phase 1 fixture helper](../crates/omasium/src/bin/omasium-cef/fixture.rs) ran the local [review document](../fixtures/review.html) on the M1 Pro in the native Wayland session. It used the staged Chromium 158.0.8127.108 and CEF 158.0.7 package, Alloy windowless mode, an 800 × 600 logical view, a fresh profile and no GPUI window. The probe varied the scale returned by `GetScreenInfo` and the value of `shared_texture_enabled`. It recorded the page’s CSS viewport and `window.devicePixelRatio`, then inspected callback metadata. The scale inputs below were simulated on one display.

| Requested scale | Expected pixels at 100% page zoom | Software buffer | Accelerated visible area | Page pixel ratio |
| --- | --- | --- | --- | --- |
| 1× | 800 × 600 | 800 × 600 | 800 × 600 | 1 |
| 1.25× | 1000 × 750 | 800 × 600 | 800 × 600 | 1 |
| 2× | 1600 × 1200 | 800 × 600 | 800 × 600 | 1 |

All six runs reached the fixture’s DOM success marker and shut down. The CSS viewport stayed 800 × 600. The higher-density cases failed the resolution check **before GPUI had any pixels to draw**. A follow-up at 2× confirmed the Rust callback wrote 2 through the C interface. A direct C ABI callback and a separate run with `--force-device-scale-factor=2` still yielded 1. The [scale fix](#22-fix-scale-and-geometry) below addresses this result.

**Accelerated output exists on this machine.** Despite the Windows-only comment in the pinned [Linux window settings](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/internal/cef_types_linux.h), the three shared-texture runs delivered `OnAcceleratedPaint`. Each reported a single BGRA8888 plane, offset 0, stride 3200, reported size 1,920,000 bytes and modifier `0x0c00000000000002`. That is the [Apple compressed tiled layout](https://github.com/torvalds/linux/blob/master/include/uapi/drm/drm_fourcc.h). A familiar row stride is insufficient to treat this memory as a linear bitmap.

A separate Vulkan capability query on the Apple M1 Pro (G13S C0) reported one plane for that modifier and import/export support for `B8G8R8A8_UNORM` with transfer-source, sampled and combined transfer-destination plus sampled usage. It also advertised sync-file semaphore import and export. **Still unverified** are an actual image import, correct colors, producer synchronization, safe reuse and drawing through GPUI. The first accelerated runs logged Skia mailbox errors around immediate close. A delayed-close comparison did not reproduce those messages. Include immediate close in the stress test.

The [x86_64 Phase 1 host](implementation.md#first-machine-inventory) used llvmpipe. It remains useful for regression tests. Hardware results require an x86_64 Wayland session with an accessible GPU. No hardware conclusion transfers from the Apple modifier to another driver.

### Phase 1 baseline

| Code | Current behavior | Phase 2 change |
| --- | --- | --- |
| [CEF callbacks](../crates/omasium/src/bin/omasium-cef/live.rs) | The CEF UI thread writes a full BGRA image into the same stream as navigation events. The view accepts logical or scaled dimensions and ignores popup pixels. | Separate control from frame delivery, prove output scale, and handle two surface types. |
| [Transport](../crates/omasium/src/engine.rs) and [messages](../crates/omasium/src/lib.rs) | A bounded receiver limits queued allocations. A blocked socket write can still hold up CEF. A document number alone cannot distinguish two resizes to the same size. | Keep control responsive during frame congestion. Identify each surface, layout and frame independently. |
| [GPUI page](../crates/omasium/src/web.rs) | Each paint becomes a new CPU-backed `RenderImage`. Pointer coordinates subtract a fixed toolbar height. | Draw an owned GPU texture in the measured page rectangle. Share the geometry with input, popups, accessibility and IME. |
| [GPUI 0.3.0](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui/src/window.rs) | `paint_surface` is Apple-platform specific. The pinned [wgpu renderer](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_renderer_wgpu/src/wgpu_renderer.rs) skips surface and native-view batches. | Test one small Linux surface implementation. Keep the existing clipping, ordering and window presentation machinery. |
| [wgpu-hal 31.0.1](https://github.com/gfx-rs/wgpu/blob/v31.0.1/wgpu-hal/src/vulkan/device.rs) | The Vulkan backend exposes `texture_from_dmabuf_fd` for a single plane. It consumes an owned descriptor. | Check the actual GPUI device, enabled extensions, layout, usage and synchronization. Do not pass CEF’s borrowed descriptor directly. |

For scale, one 1600 × 1200 BGRA frame is 7.68 MB. At 60 frames per second, one full copy moves **461 MB/s** before the socket reader and texture upload. The current helper requests 30 fps. Measure the actual cadence before comparing either path.

## Implementation order

Start with 2.1. Then 2.2 (scale), 2.3 (ownership) and the first accessibility action in 2.7 can proceed independently. Use a synthetic texture to start 2.4 while the CEF work is in progress. The combined window test needs the actual helper texture. Pointer and IME work can use software frames once the geometry is correct.

### 2.1 Make frame production observable

Run `target/debug/omasium --check-frames --output target/frame-diagnostics.json` after a [CEF build](../README.md#check-frame-production). It runs the [local frame fixture](../fixtures/frames.html) once per mode and scale in a disposable profile. The original `--check-fixture` green-pixel assertion stays independent.

**Reading a report.** Start with `first_failing_stage` in each case. The five stages are fixture, callback, resolution, import and presentation. A shared-texture request that yields only software paints fails the callback check. An unavailable hardware path is untested. The Vulkan section describes a host adapter's advertised capabilities. It cannot prove which device produced the frame or that Omasium can import it. The report includes the lockfile and fixture hashes and omits page text and raw file descriptors.

**Asahi verification · 2026-12-16.** On the M1 Pro with 16 KiB pages, all six native Wayland cases passed the fixture and callback checks. Both modes delivered 800 × 600 pixels at DPR 1 for every requested scale. The four higher-scale cases failed first at resolution, so the diagnostic wrote the report and exited 1. The accelerated 2× case reported `callback=pass`, `resolution=fail`, `import=untested` and `presentation=untested`.

For the headless control, unset `WAYLAND_DISPLAY`, `WAYLAND_SOCKET` and `DISPLAY` for the diagnostic process. Software delivered 800 × 600, 1000 × 750 and 1600 × 1200 at DPR 1, 1.25 and 2. Accelerated cases were untested. This narrows the next investigation to the platform-dependent path. The scale inputs were simulated on one display. A physical x86_64 Wayland GPU and a real output move remain unverified.

### 2.2 Fix scale and geometry

Use a single layout snapshot for the measured GPUI page bounds, output scale, logical CEF view, expected pixel extent and a monotonically increasing geometry revision. Update it on layout, rail or inspector changes, fullscreen and output moves. Resize and scale changes can arrive separately.

1. Compare a fixed scale at browser creation with a live change after the first commit. Trace [CEF screen updates](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/libcef/browser/osr/render_widget_host_view_osr.cc), `NotifyScreenInfoChanged`, `WasResized`, the page’s pixel ratio and the next paint. Repeat with the smallest upstream CEF windowless sample if these disagree. Check the same runtime revision before considering a package change.
2. Keep CSS layout and CEF mouse coordinates in logical view units. Subtract the measured page origin once. Convert to device pixels only at an API boundary that calls for them. Snap outer edges consistently at fractional scale. Keep page zoom independent of output scale.
3. Reject frames from retired layouts. During a resize, inhibit page clicks until the pixels and hit-test geometry agree. Retain the old image only within the same document, clipped to the page slot. Clear immediately on navigation, crash or profile switch.

**Exit test.** The three expected sizes above pass at 100% zoom. Add an odd-sized view, move 1× → 1.25× → 2× → 1×, then repeat at non-default page zoom. Check one-pixel lines, the four corner targets, text selection and the caret. The page must remain usable during a failed scale negotiation, with the fallback identified in diagnostics.

#### Scale verification · 2026-12-16

Chromium’s Wayland fractional-scale path can replace the scale supplied by CEF with 1 for a windowless view. GPUI owns the actual Wayland surface. The helper disables `WaylandFractionalScaleV1` on Wayland and reports GPUI’s measured scale through CEF. A private Sway control reproduced the logical-size fallback with the flag removed. Recheck the workaround on Chromium upgrades.

On the Asahi M1 Pro, both software and accelerated callbacks passed at 1×, 1.25× and 2×. The 800 × 600 view yielded 800 × 600, 1000 × 750 and 1600 × 1200 pixels. The 777 × 533 view yielded 777 × 533, 972 × 667 and 1554 × 1066. These measurements cover frame production. GPUI texture presentation has a separate test in 2.4.

The live geometry test checks four corners, stale clicks, text editing, navigation and scale changes at normal and 125% zoom. Use `omasium://geometry/` for manual checks. Moving the window between physical outputs and repeating on x86_64 hardware remain open.

### 2.3 Prove buffer ownership outside the window

Keep the separate helper. [CEF recycles its source after the callback](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_render_handler.h). Duplicating the descriptor keeps a reference to the allocation. It gives no guarantee that the next Chromium frame will leave the contents intact.

```text
CEF helper                                  GPUI process
borrow source inside OnAcceleratedPaint
  wait for source readiness
  copy into a free Omasium GPU image
  finish reads of CEF's source
return source to CEF
  publish owned slot + sequence ──────────► acquire slot, wait for readiness
                                            sample inside the GPUI scene
  recycle after GPU completion ◄─────────── release slot after its final use
```

- Start with one supported single-plane BGRA layout. Verify [DMA-BUF compatibility](https://docs.vulkan.org/refpages/latest/refpages/source/VK_EXT_external_memory_dma_buf.html) and the [exact modifier and usage](https://docs.vulkan.org/refpages/latest/refpages/source/VK_EXT_image_drm_format_modifier.html) on each side. Check device identity and plane bounds. Explicitly reject unknown layouts. Never guess linear storage from a missing modifier.
- Establish how producer readiness is signaled. The [pinned Linux callback structure](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/internal/cef_types_linux.h) has no explicit fence field. Check the driver’s [DMA-BUF synchronization contract](https://docs.kernel.org/driver-api/dma-buf.html). For the first proof, wait for GPU copy completion inside the callback and measure that wait. Queue submission alone is insufficient. A production path must preserve the same source lifetime and keep the UI responsive.
- Before GPUI integration, use a small consumer to check the moving frame number, asymmetric corners, alpha, crop and channel order **after** the callback returns. Hold one owned frame while newer ones arrive. Read back only in verification runs.

**Exit test.** The held image stays unchanged over 1,000 later paints, all sampled signatures match, and resource counts return to baseline. If the driver cannot establish safe access within the callback, stop this path and record the precise missing guarantee.

### 2.4 Draw the owned image in GPUI

Prove the two sides independently. First draw a synthetic GPU checkerboard under a GPUI overlay. Then substitute the verified helper image. This distinguishes a scene integration problem from a CEF import problem.

- Try one isolated change to GPUI’s scene and wgpu renderer. Give the surface an opaque resource ID, bounds, clip and draw order. Resolve it on the renderer’s existing device. Keep Vulkan objects, file descriptors and unsafe imports outside the application view code. Avoid a second swapchain.
- Keep reliable lifecycle and focus messages on the control channel. Use a separate private Unix socket for frame messages and descriptor passing via `SCM_RIGHTS`. Transfer Omasium-owned images at allocation time. Subsequent messages reference a pool generation, slot and sequence, with synchronization data as required.
- Start with three full-page slots per active view. Track free → copying → ready → in use → released. Retire a superseded ready frame safely. If every slot is busy, skip the incoming frame and request a fresh paint when capacity returns. Never reclaim a slot on receipt of a message alone. Retain a displayed image until GPUI no longer needs it for redraw and the GPU has completed its last use.
- Match the session, document, geometry, surface kind, pool and sequence before presenting. Drop stale updates and close their transferred resources. A CEF paint callback carries no Omasium document ID. Test a rapid A → B → A navigation with a distinct marker on every document and refuse to show an old marker under a newly committed origin. Rebuild on device loss. Throttle hidden views and request a fresh frame on reveal. Keep the software path selectable for diagnosis. If the accelerated path fails, keep browser controls available. Offer a software reload with a warning about unsaved form data if recreating the view is necessary.

**Exit test.** A busy page cannot delay closing the window or focusing the address field. Steady-state accelerated scrolling performs zero full-frame CPU transfers. If this requires a second renderer or a broad GPUI fork, review the embedding choice before adding more graphics code.

#### GPU presentation verification · 2026-12-17

`omasium --check-surface` verifies synthetic GPU checkerboard rendering, overlay draw order, clipping, GPU-completion-gated release and `cpu_upload_bytes=0` through GPUI’s patched `gpui_renderer_wgpu` `ExternalSurfaceRegistry`. `omasium --accelerated` wires Phase 2.3’s `GpuFrameProducer` and CEF `OnAcceleratedPaint` into the private `SOCK_SEQPACKET` + `SCM_RIGHTS` `FrameChannel` using Phase 2.2’s `PageLayout` revision as the geometry epoch. See [Phase 2.4 results](phase-2-4-results.md) for hardware measurements, fail-closed checks and remaining API limits.

### 2.5 Compose overlays and route pointer input

Use this paint order, then hit-test from the top down.

| Layer | Behavior to prove |
| --- | --- |
| Browser dialog or palette | Captures relevant keys and pointer events. Dismissing it never activates the underlying page. |
| Origin, rail and inspector | Browser-owned bounds. Folding or resizing them updates the page rectangle once. |
| CEF popup widget | Track `OnPopupShow`, `OnPopupSize` and popup paints separately. Clip to the web area. If shifted to fit, account for that offset in input. Hiding invalidates queued popup paints. |
| Main page | Handle hover, leave, cursor changes, selection, multi-click, right and middle buttons, high-resolution wheel deltas, touchpad gestures and drag cancellation. |

An HTML select menu is a popup surface. A CSS dialog is already part of the page. A link opening another browser window is a later browsing feature. Keep those cases distinct. Test a drag crossing the rail, a menu at the bottom edge, fullscreen entry and exit, and a popup racing a navigation. A captured drag must finish or cancel even when the pointer leaves the page.

**Exit test.** A fixture counts each delivered action. One click changes exactly one intended target. A click consumed by a browser overlay changes none of the page targets.

#### Pointer and overlay verification · 2026-12-16

The local [controls page](../fixtures/controls.html) counts input events and selected options. The page and menu share one measured layout with the IME. Menu images are clipped to that page and discarded on hide, navigation or a change of placement. The browser cancels drag capture when an overlay opens.

- The CEF tests exercise cursor changes, selection, multi-click, wheel input, gestures and drag cancellation. At 1×, 1.25× and 2× they open two real select menus, choose options, dismiss a menu, enter and exit fullscreen, and navigate with a menu open.
- In a private Sway session on Asahi, a virtual pointer dismissed the palette over Target A at all three scales. The page count stayed unchanged, advanced once on the next click and advanced once more after unfolding the rail and clicking the shifted target. Clicking the menu and using Down and Enter selected the next option at each scale.
- The [input smoke test](../scripts/input-smoke) types while both browser overlays are open, dismisses them and checks that the original field retains its text and focus.

These window checks use the software frame path. Physical touchpad momentum and pinch gestures, external drag payloads and accelerated popup presentation remain unverified.

### 2.6 Keyboard, text input and clipboard

The address editor, browser overlay, page and popup need one explicit focus owner. Preserve direct browser shortcuts and leave Ctrl+Space available to the input method or site. Opening a browser surface suspends page input. Restore focus only if the previous document and target are still valid.

- Route key transitions separately from text insertion. The current helper synthesizes a character event from each printable keydown. Suppress that path whenever the platform text handler supplies the text. Exercise repeat, dead keys, AltGr and a second keyboard layout.
- Connect GPUI’s `EntityInputHandler` and `Window::handle_input` to [CEF composition methods](https://cef-builds.spotifycdn.com/docs/158.0/classCefBrowserHost.html). Map preedit, commit, finish and cancel explicitly. Convert UTF-16 ranges carefully. Translate caret and composition bounds through the page geometry for the candidate window. Never block a platform text callback on a helper round trip.
- Test copy, cut, paste, selection replacement, plain text, browser-to-page focus changes and drag-and-drop with local fixtures. Avoid recording clipboard contents or composed text in telemetry.

**Exit test.** Use a real Wayland input method to compose Japanese text, cancel once and commit once. Edit an accented word and an emoji, switch to the address editor mid-composition, reopen the page and move across scales. The text appears once in the right field and the candidate list follows the caret.

#### Input verification · 2026-12-16

The GPUI page now owns a text handler. It sends key transitions separately from text, keeps a local UTF-16 selection and composition cache, and tags edits with the current document. Entering the address editor finishes the page composition. A navigation or renderer exit invalidates the previous focus target. Ctrl+Space stays available to the input method.

Run [the isolated input test](../scripts/input-smoke) on a [CEF build](../README.md#test-text-input). On the M1 Pro, a private Sway compositor and Fcitx5 with Mozc exercised cancellation, Japanese conversion and clipboard edits through the actual window. The virtual output changed from 1× to 1.25× to 2× and back with a fixed 960 × 640 logical window. Asking CEF to repaint on a scale change prevents input from staying suspended when the backing size remains unchanged. This test measures editability. Use the [frame diagnostic](#21-make-frame-production-observable) to measure source resolution.

Two checks were manual. The candidate list appeared beneath the active heading at all three scales. Clicking the address editor during composition finished the preedit in the page, and Escape returned to the draft with no address text inserted. Mozc consumed Ctrl+L during active conversion in this setup. Ctrl+L worked outside composition. Physical display moves, hardware layout switches and other input methods remain unverified.

**Limits.** Copy and cut use the page selection. Both paste shortcuts insert plain text. Rich clipboard data, page-defined clipboard event payloads and external drag sources remain open. The private transport reserves 1 KiB of a 256 KiB message for metadata. Oversized text is rejected as a unit, including any JSON escaping. A rejected paste leaves the page connected. The shell now routes pointer capture and popup focus. External text drag commands have helper coverage only.

### 2.7 Accessibility and recovery

Start the accessibility proof alongside 2.2. It can run with software frames. [Windowless CEF supplies a tree](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_browser.h) through [tree and location updates](https://github.com/chromiumembedded/cef/blob/89004482e7003e635a6178275ac8c294c1512103/include/cef_accessibility_handler.h). GPUI supports [synthetic accessibility children](https://github.com/zed-industries/gpui/blob/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui/src/elements/div.rs). The highest-risk question is how a screen reader’s action reaches the correct live DOM control.

1. Expose one heading, link and editable field beneath the GPUI page node. Key nodes by document, frame tree and node ID. Apply updates, removals and bounds changes. Avoid duplicate announcements.
2. Prove activation and focus in the reverse direction using an offscreen control. Check its actual DOM state. A read-only tree or a click at a guessed coordinate does not pass. If the binding lacks an action route, record which operation is missing before designing a bridge.
3. Use Orca to traverse the rail, article, form and browser dialog, activate a control, then return. Repeat after scroll, re-render, a changed scale and renderer recovery. Reject stale actions for removed nodes.
4. Exercise renderer exit, helper disconnect, delayed GPU completion, close during resize, monitor removal and suspend/resume. Simulate device loss in the test backend first. Verify fresh images, correct input ownership and cleanup after each recovery.

**Exit test.** The same form is usable by keyboard, pointer, IME and Orca. Recovery leaves the trusted shell usable, with no orphan helpers, permanently occupied slots or stale accessible nodes.

#### Accessibility and recovery verification · 2026-12-17

`omasium-cef` exposes live Chromium accessibility trees and bounds updates keyed by `(document, tree_id, node_id)` and routes reverse actions (`Focus`, `Activate`, `ScrollIntoView`, `SetValue`) through in-process CDP without fabricated coordinates or an open debugging port. GPUI projects synthetic AccessKit nodes beneath the measured `WebView`, unifies the modal `"Page details"` dialog (`Ctrl+Shift+D` and toolbar `ⓘ`) with Phase 2.5’s overlay occlusion and Phase 2.6’s `PageInput` focus suspension, and clears stale web nodes on navigation, renderer exit, and helper disconnect.

- Verified on Asahi Linux (Apple M1 Pro, 16 KiB pages): **95/95** CEF tests, **70/70** default tests, `scripts/a11y-smoke` (**8/8** AT-SPI checks in private Sway), `scripts/input-smoke` (**12/12** Fcitx5/Mozc + overlay checks), and live private Sway `--accelerated` + `OMASIUM_FORCE_A11Y=1` navigation and resize (`cpu_upload_bytes=0`, zero software frames).
- See [Phase 2.7 accessibility record](phase-2-accessibility.md) for upstream API gaps (`accesskit_atspi_common` `EditableText`, CEF reverse action/CDP bridge) and remaining hardware limits (Orca not installed locally, physical monitor unplug, suspend/resume).

## Acceptance and decisions

Run the [Phase 1 suite](../scripts/live-smoke) throughout. Add a long page with deterministic animation and a local video with a frame counter. For each physical GPU, record driver, output, refresh rate, scale, renderer, actual frame mode and fallback reason. Test a stationary page, sustained scroll, video under an overlay, resize, mixed displays and recovery. Keep virtual-display results separate.

| Measure | How to interpret it |
| --- | --- |
| Input to visible response | Correlate a fixture action with its first changed frame. Report p50 and p95. Distinguish callback arrival, GPU submission and presentation feedback. If presentation is unavailable, label the last observed stage. |
| Frame pacing | Compare the requested cadence with observed callbacks and presentation during continuous motion. Count producer misses, intentionally superseded frames and late presentations separately. |
| Resource use | Record full-frame CPU bytes, GPU copy time, callback wait time, peak retained images, open descriptors, process-tree PSS and idle CPU. Repeat a 10-minute scroll and 100 resize/popup cycles. Check for growth after warm-up. |
| Correctness | Zero wrong-target events, stale document frames, duplicated commits, corrupted signatures or lost browser controls. Record results for each hardware and scale combination separately. |

The slot count and stress durations are proposed starting values. Set latency and pacing budgets from the first hardware traces. A software fallback protects usability while investigating an issue. It cannot satisfy the accelerated acceptance test.

**Decision at the end of Phase 2.** Keep Rust, GPUI and CEF if the owned-frame path, scene integration and accessible input work on both targets. If an exact layout fails, test a compatible owned output format. If the host integration fails, isolate one small renderer change. If safe reuse, interactive latency or a usable accessibility action path still requires a permanent platform fork, revisit the [toolkit trade-offs](plan.md#qt-quick-versus-gpui) with that evidence.
