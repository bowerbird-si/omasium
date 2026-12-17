---
title: "Zero-Copy DMA-BUF Composition on Wayland"
url: "https://wayland.freedesktop.org/notes/dmabuf-zero-copy"
canonical_url: "https://wayland.freedesktop.org/notes/dmabuf-zero-copy"
author: "Elena Lindqvist"
published: "2026-12-12"
word_count: 78
reading_time_min: 1
saved_at: "2026-12-16T10:42:00Z"
---

# Zero-Copy DMA-BUF Composition on Wayland

Modern Linux compositors pass GPU frame buffers across process boundaries using Linux **DMA-BUF** file descriptors[^1]. Avoiding CPU readback keeps frame pacing steady on high-refresh Wayland displays, even under heavy memory pressure.

![DMA-BUF zero-copy pipeline diagram](https://wayland.freedesktop.org/assets/dmabuf-pipeline-2x.png)
*Figure 1: Single-plane DMA-BUF import directly into the wgpu swapchain.*

## Explicit Synchronization

Explicit sync fences let the producer signal GPU completion without blocking the compositor thread. Consult the [Wayland sync protocol](https://wayland.freedesktop.org/docs/sync?ref=main) for details[^2].

[^1]: Linux kernel `dma-buf` buffer sharing framework.
[^2]: See `linux-drm-syncobj-v1` specification.
