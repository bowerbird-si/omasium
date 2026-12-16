# Phase 2.3 · Offscreen GPU Ownership Results

[Phase 2 plan](phase-2.md#23-prove-buffer-ownership-outside-the-window)

## Summary

Phase 2.3 proves Linux DMA-BUF import, producer synchronization, exact single-plane layout validation, GPU-to-GPU copy into an Omasium-owned exportable image, and copy completion before returning CEF's borrowed buffer — entirely outside the GPUI window and without CPU fallback.

On the Apple M1 Pro (Asahi Linux, Mesa 26.3.0-devel Borealis / Honeykrisp), an independent verification consumer on a separate Vulkan device imported Omasium-owned `DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED` (`0x0c00000000000002`) BGRA8888 images after `OnAcceleratedPaint` returned, verified exact BGRA channel order, asymmetric corners, premultiplied alpha (transparent, 50% alpha, opaque), moving frame barcode/checksum, and held one owned frame byte-for-byte unchanged across **1,000 subsequent CEF paints** while cycling the remaining two slots of a 3-slot pool.

## Reproduce the test

Build with `cargo build --locked --features cef -j 1`. The two hardware tests in `cargo test --locked --features cef --test gpu_ownership -- --nocapture` require an accessible Vulkan GPU. The CEF case additionally requires a Wayland display. Check for an explicit `untested` message on machines without hardware access.

For a separate report from a native Wayland session, run the embedded local fixture with a disposable home.

```sh
(
  scratch=$(mktemp -d) || exit 1
  trap 'rm -rf -- "$scratch"' EXIT
  export HOME="$scratch" TMPDIR="$scratch"
  export XDG_CONFIG_HOME="$scratch/config" XDG_CACHE_HOME="$scratch/cache"
  export XDG_DATA_HOME="$scratch/data" XDG_STATE_HOME="$scratch/state"
  target/debug/omasium-cef --verify-gpu-ownership --ozone-platform=wayland \
    --disable-background-networking --disable-component-update --disable-sync --no-first-run \
    --target-later-paints=1000 --deadline-secs=65 --json-out="$PWD/target/gpu-ownership.json"
)
```

## Verification after integration with keyboard input and diagnostics

The integrated build used lockfile SHA-256 `6850b0d1b7e96aa5f81290d3b8aadcd96599ce8767d7588cd893debce510176d`. Both sizes passed all 12 checks, including three immediate closes each. Both ended with zero DMA-BUF and sync-file descriptors. The count of all descriptors in the active CEF process varied. The separate synthetic test checks the overall descriptor count after teardown.

| Physical frame | Later paints | Held hash before and after | Copy and wait p50 / p95 | Whole callback p50 / p95 |
| --- | ---: | --- | --- | --- |
| 800 × 600 | 1,000 | `0xe2f1e88f42d47c25` | 537 / 637 µs | 631 / 844 µs |
| 1600 × 1200 | 100 | `0x2b62ead9e1127425` | 590 / 716 µs | 687 / 920 µs |

The larger run used `--width=1600 --height=1200 --target-later-paints=100`. These measurements cover the producer and verification consumer on this machine. A GPUI window, video decoding and GPU contention are separate tests.

## Initial standalone test environment and provenance

| Field | Observed value |
| --- | --- |
| Date | 2026-12-16 |
| Host / Kernel | `Linux 7.3.0-11-1-ARCH aarch64` (Wayland session `wayland-1`, `/dev/dri/renderD128`) |
| Runtime | Chromium `158.0.8127.108` · CEF `158.0.7` · API `15800` · `chrome-sandbox` API `1` |
| GPU | `Apple M1 Pro (G13S C0)` (`vendor=0x10005`, `device=0x6000`, `integrated_gpu`) |
| Vulkan / Driver | Vulkan `1.4.363` · `Borealis` (`Mesa 26.3.0-devel (git-2ca4e495d9), Borealis, derived from Honeykrisp`) |
| DRM nodes | primary `(226, 1)`, render `(226, 128)` |
| Vulkan sync & foreign queue | `VK_EXT_queue_family_foreign=true`, `SYNC_FD importable=true`, `SYNC_FD exportable=true` |
| `Cargo.lock` SHA-256 | `730b3882bcbad8191345cd4334c096f27f51fbe38ee03493607d4212dfefad7e` |
| `fixtures/gpu-ownership.html` SHA-256 | `7dfd6597698ba0932adff0b5240ccdd367d78e247b73779eead3de12deadde7d` |

## Synchronization and Ownership Contract

1. **Source readiness**: CEF's Linux `cef_accelerated_paint_info_t` has no explicit fence field. Inside `OnAcceleratedPaint`, `GpuFrameProducer::copy_from_borrowed` snapshots the source DMA-BUF's kernel `dma_resv` writer fences via `DMA_BUF_IOCTL_EXPORT_SYNC_FILE(DMA_BUF_SYNC_READ)` and imports the returned `sync_file` into a Vulkan wait semaphore (`VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT`, `TEMPORARY` transference). Any non-DMA-BUF descriptor or unsupported sync ioctl fails closed (`GpuError::UnsupportedSync`).
2. **Exact single-plane validation**: Only `BGRA_8888` (`VK_FORMAT_B8G8R8A8_UNORM`) with `plane_count == 1`, explicit non-`DRM_FORMAT_MOD_INVALID` modifier, non-negative fd, in-bounds `visible_rect`, valid `stride >= coded_width * 4`, and kernel DMA-BUF allocation size (`lseek(SEEK_END)`) covering the declared plane and Vulkan memory requirements is accepted. Unknown or unsupported modifiers fail closed without guessing linear storage.
3. **Temporary import + GPU completion before return**: CEF's borrowed fd is duplicated (`F_DUPFD_CLOEXEC`) strictly for the temporary `VkImage` + dedicated `VkDeviceMemory` import inside `copy_from_borrowed`. The producer submits `vkCmdCopyImage` (acquiring from `VK_QUEUE_FAMILY_FOREIGN_EXT` in `VK_IMAGE_LAYOUT_GENERAL` to preserve compressed metadata and releasing the Omasium-owned exportable slot back to `VK_QUEUE_FAMILY_FOREIGN_EXT` in `VK_IMAGE_LAYOUT_GENERAL`), exports a readiness `sync_file` semaphore (and attaches it via `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`), waits for `vkWaitForFences` completion, and destroys the temporary source `VkImage` and `VkDeviceMemory` **before returning from `OnAcceleratedPaint`**.
4. **Independent consumer verification**: After `OnAcceleratedPaint` returns (via a posted UI task), `GpuFrameConsumer` on a **separate `VkInstance` + `VkDevice`** verifies matching `device_uuid`, imports the Omasium-owned exportable DMA-BUF with the exact modifier/offset/stride (matching `wgpu-hal`'s `texture_from_dmabuf_fd` parameters), waits on the readiness `sync_file`, and reads back BGRA pixels solely for verification.

## Measured Results (Apple M1 Pro)

### 1. Real CEF Offscreen Run (`omasium-cef --verify-gpu-ownership`, 800 × 600, 1,000 later paints + 3× immediate close)

- **Observed CEF metadata**: `BGRA_8888`, `plane_count=1`, `modifier=0x0c00000000000002` (`DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED`), `coded_size=800x600`, `visible_rect=[0,0,800,600]`, `offset=0`, `stride=3200`, `reported_size=1,920,000`, `has_capture_counter=true`.
- **Owned slot layout** (3-slot pool): `Bgra8888`, `800x600`, `modifier=0x0c00000000000002`, `offset=0`, `stride=3200`, `allocation_size=2,162,688` bytes.
- **Callbacks**: `1,001` `OnAcceleratedPaint`, `0` software `OnPaint`, `1,001` GPU copies completed (`1,000` later paints while holding frame `#2`).
- **Source sync observations**: `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` + `SYNC_FD` semaphore import succeeded on all `1,001` frames (`0` pending / `1,001` already signaled at callback arrival time).
- **GPU copy + fence wait latency** (1,001 samples): `min=181 µs`, `p50=524 µs`, `p95=648 µs`, `max=3,228 µs`.
- **Total `OnAcceleratedPaint` callback duration** (1,001 samples): `min=242 µs`, `p50=641 µs`, `p95=814 µs`, `max=5,141 µs`.
- **Color order, corners, alpha & held-frame immutability**:
  - Corners (BGRA): TL `[16, 48, 224, 255]`, TR `[96, 208, 32, 255]`, BL `[232, 80, 24, 255]`, BR `[176, 64, 192, 255]` — exact match on held frame and all 26 sampled later frames (`frame 2` through `frame 1002`).
  - Alpha: transparent `[0, 0, 0, 0]`, semi-transparent `[112, 80, 32, 128]` (premultiplied), opaque `[48, 160, 208, 255]`.
  - Held frame `#2` full-frame FNV-1a64 hash before 1,000 later paints: `0xe2f1e88f42d47c25`.
  - Held frame `#2` full-frame FNV-1a64 hash **after** 1,000 later paints (latest frame `#1002`, hash `0x5bbc5ddce857c425`): `0xe2f1e88f42d47c25` — **exact byte-for-byte match**.
- **Immediate-close stress**: `3/3` iterations passed (creating a fresh windowless accelerated browser, copying the first `OnAcceleratedPaint`, immediately closing on callback return, and shutting down cleanly with zero Skia mailbox errors on stderr).
- **Resource & FD baseline**:
  - `live_temp_imports_at_end=0`, `live_in_use_slots_at_end=0`, `live_retired_slots_at_end=0`.
  - Open FDs (`total / dmabuf / sync_file`): before GPU init `153 / 0 / 0`, at hold start `235 / 10 / 0`, after warmup (paint 100) `236 / 7 / 2`, after 1,000 later paints & release `241 / 8 / 1`, after main GPU drop `223 / 0 / 0`, after immediate-close drop `223 / 0 / 0`.
  - Elapsed wall time for full 1,000-paint + 3× immediate-close run: `8,490 ms`.

| Assertion | Status |
| --- | --- |
| `accelerated_callback` | **pass** |
| `layout_validation` | **pass** |
| `source_sync` | **pass** |
| `gpu_import_and_copy` | **pass** |
| `consumer_import_and_channel_order` | **pass** |
| `asymmetric_corners` | **pass** |
| `alpha_preservation` | **pass** |
| `crop_handling` | **pass** |
| `moving_frame_signature` | **pass** |
| `held_frame_over_later_paints` | **pass** |
| `immediate_close_stress` | **pass** |
| `resource_baseline_cleanup` | **pass** |

### 2. Odd-Sized CEF Run (`797 × 593`, 20 later paints)

- Observed `coded_size=797x593`, `visible_rect=[0,0,797,593]`, `stride=3188`, `reported_size=1,890,484`, owned `allocation_size=2,162,688`, `modifier=0x0c00000000000002`.
- All checked assertions passed (`copy_wait p50=448 µs`, held frame `#3` hash `0x7fb035a7e9b3e25b` unchanged through frame `#23`, `dmabuf=0` and `sync_file=0` after drop).

### 3. Standalone Vulkan Hardware Test (`hardware_synthetic_dmabuf_crop_sync_and_held_frame_over_1000_overwrites`)

- Three separate Vulkan devices (synthetic producer -> `GpuFrameProducer` -> `GpuFrameConsumer`).
- Explicitly proved **non-zero crop** (`visible_rect = (32, 24, 576, 432)` inside `coded_size = 640x480` with sentinel border pixels outside `visible_rect`), async GPU upload with `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` -> `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`, immediate overwrite of the reusable source DMA-BUF with `0xAA` garbage after every copy, held-frame byte-exact immutability across 1,000 overwrites, `DRM_FORMAT_MOD_LINEAR` path, fail-closed unsupported modifier and device-UUID mismatch checks, and exact process FD count return (`fds_final == fds_baseline`).

## Unverified Hardware Assumptions and Remaining Scope

- **Non-Asahi GPUs (AMD, Intel, NVIDIA x86_64)**: Untested on this machine. No hardware conclusion transfers from `DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED` to other drivers or multi-plane modifiers (e.g. Intel CCS); Phase 2.3 intentionally fails closed on multi-plane layouts (`plane_count != 1`).
- **Pending producer fences from CEF**: In the Asahi CEF runs, all `1,001` frames arrived with the exported `DMA_BUF_SYNC_READ` `sync_file` already signaled (`source_sync_pending_count=0`), likely because Chromium's Viz/IPC path completed GPU work before the UI thread entered `OnAcceleratedPaint`. The Vulkan semaphore wait path on genuinely unsignaled GPU writes was exercised via `SyntheticSourceGenerator` (`wait_on_host=false`), not yet under heavy Chromium WebGL/video GPU saturation.
- **Non-zero CEF `visible_rect` offset**: Both `800x600` and odd `797x593` CEF runs produced `coded_size == visible_rect` (`x=0, y=0`). Non-zero crop offsets were verified on real Asahi hardware via `SyntheticSourceGenerator`, not yet observed from CEF itself.
- **CEF log file inspection on clean exit**: `omasium-cef` deletes its temporary `cef.log` directory upon clean shutdown. Zero Skia mailbox errors appeared on stderr across the 3 immediate-close iterations, though `cef.log` contents were not persisted on clean exit.
- **Phase 2.4 GPUI scene sampling & cross-process `SCM_RIGHTS`**: Intentionally out of scope for Phase 2.3. The owned resource API (`omasium::gpu::{GpuFrameProducer, OwnedSlotDescriptor, OwnedFrameExport, FrameLayout, GpuDeviceIdentity, SlotPool, SlotState}`) provides the exact `(dmabuf_fd, modifier, stride, offset, width, height, ready_sync_fd, device_uuid)` handoff needed by `wgpu-hal`'s `texture_from_dmabuf_fd` in Phase 2.4.
- **Callback wait vs. production responsiveness**: Per `docs/phase-2.md` §2.3, this proof waits for GPU copy completion inside `OnAcceleratedPaint` (`p50=0.52 ms`, `p95=0.65 ms` at 800×600). At HiDPI sizes (e.g. 1600×1200 or 3456×2234) or under GPU contention, repeat these measurements on real pages during Phase 2.4.
