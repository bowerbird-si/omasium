---
title: "Zero-copy DMA-BUF frame ownership #482"
url: "https://github.com/omarchy/shell/pull/482"
canonical_url: "https://github.com/omarchy/shell/pull/482"
word_count: 84
reading_time_min: 1
saved_at: "2026-12-17T12:00:00Z"
---

# Zero-copy DMA-BUF frame ownership #482

*Open · ruttydm wants to merge 3 commits into main*

## Description (ruttydm)

Moves DMA-BUF swapchain registration into `omasium_surface_v2` so GPUI composites frames without CPU readback.

- [x] Register external DMA-BUF texture handles
- [ ] Verify 120 Hz pacing on Asahi aarch64

See [tracking issue #410](https://github.com/omarchy/shell/issues/410) for latency traces.

## Comment by elena

Looks clean! Make sure we release the fence when `WasHidden(true)` runs.

## Diff

### `crates/omasium/src/surface.rs`

```diff
@@ -40,4 +40,5 @@ pub fn attach_dmabuf(slot: &mut Slot, fd: RawFd) {
     slot.release_previous();
-    slot.upload_cpu_fallback(fd);
+    slot.import_external_dmabuf(fd)?;
+    slot.mark_gpu_ready();
```
