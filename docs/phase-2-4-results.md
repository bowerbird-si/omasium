# Phase 2.4 · End-to-End Accelerated GPU Presentation Results

[Phase 2 plan](phase-2.md#24-draw-the-owned-image-in-gpui) · [Phase 2.3 producer results](phase-2-3-results.md)

## Summary

Phase 2.4 now wires Phase 2.3's `GpuFrameProducer` and CEF's `OnAcceleratedPaint` into the private `SOCK_SEQPACKET` + `SCM_RIGHTS` `FrameChannel` consumed by GPUI's `OwnedFrameConsumer` and patched `gpui_renderer_wgpu` `ExternalSurfaceRegistry`.

Opt-in accelerated local browsing (`omasium --accelerated` or `OMASIUM_RENDER_MODE=accelerated`) renders actual local `omasium://` documents (`omasium://journal/`, `omasium://draft/`) end-to-end on the Apple M1 Pro GPU with **zero full-frame CPU pixel uploads** (`cpu_upload_bytes=0`), bounded 3-slot DMA-BUF pooling transferred once per pool generation, GPU-completion-gated `SlotReleased` recycling, and explicit fail-closed behavior whenever hardware DMA-BUF guarantees are unmet. Normal software browsing (`--software`, default), `--check-frames`, `--check-surface`, input/IME, and Chromium sandboxing remain intact.

## What Was Wired

- **Producer IPC (`crates/omasium/src/gpu/vulkan.rs`)**: Added `GpuFrameProducer::new_for_device` (UUID-matched hardware Vulkan selection), `set_allowed_modifiers` (intersection of producer exportable and consumer importable single-plane BGRA8888 DRM modifiers), `export_active_pool` (one-time allocation-time DMA-BUF fd duplication), `mark_slot_in_use` (transitions `Ready -> InUse` before sending `FrameReady` with zero steady-state DMA-BUF fds), and `force_reallocate_pool`.
- **Helper accelerated bridge (`crates/omasium/src/bin/omasium-cef/accelerated.rs`)**: Isolated module handling the `OMASIUM_FRAME_SOCKET_FD` handshake, fail-closed capability/UUID/modifier/headless/software-fallback validation, `OnAcceleratedPaint` -> GPU copy -> `PoolAllocate` + `FrameReady` (`ProducerCompleted`), non-blocking `MSG_DONTWAIT` sending (`FrameChannel::send_producer_nonblocking` so the cloned blocking `omasium-frame-rx` reader is unaffected), `ProducerCongested` on `PoolExhausted`, navigation commit/load gating, resize geometry revision lockstep, hidden-view throttling (`was_hidden`), device-loss rebuilds, and clean shutdown before `cef::shutdown()`.
- **Consumer wakeup & stale-frame handling (`crates/omasium/src/gpu_surface.rs`, `crates/omasium/src/slot_pool.rs`, `crates/omasium/src/web.rs`)**:
  - Event-driven GPU-completion/device-loss wake channel (`OwnedFrameConsumer::set_release_waker`) so `SlotReleased` and `RequestPoolRebuild` flush back to the helper immediately without polling or pool deadlock.
  - Retired-pool `SlotReleased` emission in `SlotPool::mark_binding_released` so pre-resize GPU images and DMA-BUF fds are freed promptly after GPU work finishes.
  - Benign stale `PoolAllocate` rejection (`StaleGeometry`, `StalePool`, `WrongSession`, `WrongSurface`) closes transferred fds without falsely poisoning accelerated mode during rapid resizes.
  - Cross-socket ordering buffer (`pending_future_frame`) holds at most one `FrameReady` whose `document > live.document` without presenting until `Update::Committed` arrives on the control socket.
  - Marks `page_input` ready on accelerated frame presentation so keyboard/IME/form input works identically in accelerated mode.

## Measured Verification (Apple M1 Pro · 2026-12-17, rebased on Phases 2.2 and 2.5)

Environment: `Linux mbp 7.3.0-11-1-ARCH aarch64`, Apple M1 Pro (`G13S C0`), Mesa `26.3.0-devel` Borealis/Honeykrisp, Chromium `158.0.8127.108` / CEF `158.0.7`.

1. **Full Rust test suite**: `cargo fmt --check`, Clippy (`-D warnings`) for both default and `--features cef` builds, **88/88 CEF tests** (including `tests/gpu_accelerated_live.rs` 5/5, `tests/gpu_ownership.rs` 8/8, `tests/gpu_surface.rs` 4/4, `tests/geometry.rs` 3/3, `tests/pointer_popup.rs` 3/3, `tests/input_ime.rs` 6/6, `tests/engine.rs` 5/5, `tests/launch.rs` 3/3, and 51 unit tests) and **65/65 default (non-CEF) tests** passed.
2. **Real local pages through `omasium-cef --live` -> `FrameChannel` -> GPUI `OffscreenSurfaceRenderer` (`tests/gpu_accelerated_live.rs`)**:
   - `omasium://journal/` rendered with `#f6f3eb` paper + `#efd5a2` SVG sky under a GPUI white overlay quad, `cpu_upload_bytes == 0`, `0` software `Update::Paint` frames.
   - `Journal (doc 1) -> Draft (doc 2) -> Journal (doc 3)` verified zero `journal.html` SVG sky leakage into `draft.html`, `#21594c` button pixels on `draft.html`, and fresh `journal.html` pixels on doc 3.
   - `Control::Resize` (`PageLayout::from_view(2, 900, 550, 1.0)`) rebuilt pool generation `2`, presented `900x550`, and released retired pool `1` slots.
   - Hidden throttle -> reveal and simulated `DeviceLost` -> refreshed `Capabilities` + `RequestPoolRebuild` rebuilt pool generation `3` and presented fresh frames.
   - Fail-closed tests verified `AcceleratedUnavailable` with `0` software frames on software consumer capabilities, device UUID mismatch, incompatible modifier list, and headless/`--disable-gpu` helper launch.
3. **Real GPUI window in isolated private headless Sway (`WLR_BACKENDS=headless WLR_RENDERER=gles2`)**:
   - `omasium --check-surface` passed with `checkerboard=pass`, `zero_cpu_upload=pass`, `cpu_upload_bytes=0`, and `dmabuf_import_supported=true`.
   - `omasium --accelerated omasium://journal/`: presented doc 1 (`960×598`, `cpu_upload_bytes=0`, `0` software frames), toggled the Phase 2.5 browser rail open and closed (`Ctrl+B`, geometry revisions `2` and `3`, rebuilding owned GPU pools on each measured layout change), opened and dismissed the command palette (`Ctrl+K` / `Esc`), navigated via `Ctrl+L` to `omasium://draft/` (doc 2 GPU frame), resized output to `1100×700` (`geom=4`), navigated Back (`Alt+Left`, doc 3 GPU frame), and closed cleanly via `Ctrl+W` with `CEF shut down cleanly` and zero software frames.

## Exact Remaining Gaps and API Limitations

- **CEF `OnAcceleratedPaint` lacks a compositor document/navigation epoch**: CEF's `cef_accelerated_paint_info_t` carries no Omasium document ID or Chromium `LocalSurfaceId`. The helper gates accelerated publishing between `OnLoadStart` and `OnLoadEnd`/`OnLoadingStateChange(busy=false)`, calls `host.invalidate(PaintElementType::VIEW)` once loaded, and checks `capture_counter` (handling capturer reset on cross-origin swaps). While `Journal -> Draft -> Journal` passed with zero stale leakage, a rapid same-origin navigation where an in-flight Viz frame arrives after `OnLoadEnd` with a higher `capture_counter` cannot be distinguished by the CEF C API alone.
- **Synchronous GPU copy wait inside `OnAcceleratedPaint` & `wgpu-hal` semaphore gap**: `GpuFrameProducer::copy_from_borrowed` waits for `vkWaitForFences` inside `OnAcceleratedPaint` (proven ~0.5 ms p50 at 800×600 on M1 Pro) and publishes `ProducerSync::ProducerCompleted`. Pinned `wgpu-hal 31.0.1` does not enable `VK_KHR_external_semaphore_fd`, so GPU-side `sync_file` wait on GPUI's queue is unavailable (any `ProducerSync::SyncFile` falls back to off-UI-thread `poll`).
- **Accelerated popups (`PaintElementType::POPUP`)**: Main page (`SurfaceKind::MainPage`) shares Phase 2.2's `PageLayout` revision and Phase 2.5's browser overlays; CEF popup widgets currently remain on the software popup paint path.
- **Hardware coverage**: Verified on Apple M1 Pro (Asahi Linux, `DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED`). Physical x86_64 GPUs (AMD/Intel/NVIDIA), multi-plane modifiers (intentionally fail-closed), real `VK_ERROR_DEVICE_LOST` (only simulated via `simulate_device_lost_for_test`), and live llvmpipe GPUI window fail-closed UI (no `lvp_icd*.json` installed on this machine; covered at the helper/protocol/consumer level in `tests/gpu_accelerated_live.rs` and `tests/gpu_surface.rs`) remain unverified on hardware.
