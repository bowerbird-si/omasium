//! Opt-in standalone offscreen verification path for Phase 2.3.
//!
//! Invoked via `omasium-cef --verify-gpu-ownership`. Exercises CEF's Linux
//! `OnAcceleratedPaint` with `shared_texture_enabled = 1`, copies each borrowed
//! DMA-BUF on the real GPU into an Omasium-owned exportable image with source
//! sync and completion BEFORE returning CEF's borrowed image, then inspects
//! owned frames on an independent consumer `VkDevice` strictly AFTER the
//! callback returns. Holds one owned frame unchanged across 1,000 later paints
//! and includes an immediate-close stress subtest inside the single CEF message
//! loop.

use std::cell::RefCell;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use cef::*;
use omasium::gpu::{
    BorrowedDmaBufFrame, BorrowedDmaBufPlane, ConsumerImportedImage, CropRect, FdSnapshot,
    FrameInspection, FrameLayout, GpuDeviceIdentity, GpuError, GpuFrameConsumer, GpuFrameProducer,
    ModifierSupport, PixelFormat, inspect_bgra_frame, modifier_name, open_fd_snapshot,
};
use serde::Serialize;

const FIXTURE_HTML: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/gpu-ownership.html"
));

const DEFAULT_WIDTH: i32 = 800;
const DEFAULT_HEIGHT: i32 = 600;
const DEFAULT_TARGET_LATER_PAINTS: u64 = 1_000;
const DEFAULT_DEADLINE_SECS: u64 = 60;
const POOL_SLOTS: usize = 3;
const IMMEDIATE_CLOSE_ITERATIONS: u32 = 3;

#[derive(Clone, Debug)]
struct Options {
    width: i32,
    height: i32,
    target_later_paints: u64,
    deadline_secs: u64,
    json_out: Option<PathBuf>,
    run_immediate_close: bool,
}

impl Options {
    fn from_env() -> Result<Self> {
        let mut opts = Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            target_later_paints: DEFAULT_TARGET_LATER_PAINTS,
            deadline_secs: DEFAULT_DEADLINE_SECS,
            json_out: None,
            run_immediate_close: true,
        };
        for arg in env::args().skip(2) {
            if let Some(v) = arg.strip_prefix("--width=") {
                opts.width = v.parse().context("invalid --width")?;
            } else if let Some(v) = arg.strip_prefix("--height=") {
                opts.height = v.parse().context("invalid --height")?;
            } else if let Some(v) = arg.strip_prefix("--target-later-paints=") {
                opts.target_later_paints = v.parse().context("invalid --target-later-paints")?;
            } else if let Some(v) = arg.strip_prefix("--deadline-secs=") {
                opts.deadline_secs = v.parse().context("invalid --deadline-secs")?;
            } else if let Some(v) = arg.strip_prefix("--json-out=") {
                opts.json_out = Some(PathBuf::from(v));
            } else if arg == "--skip-immediate-close" {
                opts.run_immediate_close = false;
            }
        }
        ensure!(
            opts.width >= 512 && opts.height >= 360,
            "viewport too small"
        );
        ensure!(opts.deadline_secs >= 5, "deadline must be >= 5s");
        Ok(opts)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pass,
    Fail,
    Unsupported,
    Untested,
}

#[derive(Clone, Debug, Serialize)]
struct ObservedCefMetadata {
    format: String,
    plane_count: i32,
    modifier: String,
    modifier_name: String,
    coded_width: i32,
    coded_height: i32,
    visible_rect: [i32; 4],
    content_rect: [i32; 4],
    plane0_offset: u64,
    plane0_stride: u32,
    plane0_reported_size: u64,
    has_capture_counter: bool,
}

#[derive(Clone, Debug, Serialize)]
struct TimingSummary {
    samples: usize,
    min_us: u64,
    p50_us: u64,
    p95_us: u64,
    max_us: u64,
}

impl TimingSummary {
    fn from_samples(mut samples: Vec<u64>) -> Self {
        if samples.is_empty() {
            return Self {
                samples: 0,
                min_us: 0,
                p50_us: 0,
                p95_us: 0,
                max_us: 0,
            };
        }
        samples.sort_unstable();
        let n = samples.len();
        Self {
            samples: n,
            min_us: samples[0],
            p50_us: samples[n / 2],
            p95_us: samples[(n * 95) / 100],
            max_us: samples[n - 1],
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct Assertions {
    accelerated_callback: Status,
    layout_validation: Status,
    source_sync: Status,
    gpu_import_and_copy: Status,
    consumer_import_and_channel_order: Status,
    asymmetric_corners: Status,
    alpha_preservation: Status,
    crop_handling: Status,
    moving_frame_signature: Status,
    held_frame_over_later_paints: Status,
    immediate_close_stress: Status,
    resource_baseline_cleanup: Status,
}

#[derive(Clone, Debug, Serialize)]
struct VerificationReport {
    requested_width: i32,
    requested_height: i32,
    target_later_paints: u64,
    pool_slots: usize,
    producer_device: GpuDeviceIdentity,
    consumer_device_uuid_matched: bool,
    supported_single_plane_modifiers: Vec<ModifierSupport>,
    observed_cef_metadata: Option<ObservedCefMetadata>,
    owned_slot_layout: Option<FrameLayout>,
    software_paint_callbacks: u64,
    accelerated_paint_callbacks: u64,
    successful_gpu_copies: u64,
    later_paints_while_holding: u64,
    source_sync_pending_count: u64,
    source_sync_already_signaled_count: u64,
    copy_wait_timing: TimingSummary,
    callback_total_timing: TimingSummary,
    held_initial_inspection: Option<FrameInspection>,
    held_final_inspection: Option<FrameInspection>,
    sampled_later_inspections: usize,
    sampled_frame_numbers: Vec<u32>,
    latest_inspection: Option<FrameInspection>,
    immediate_close_iterations_passed: u32,
    immediate_close_iterations_requested: u32,
    fds_before_gpu_init: Option<FdSnapshot>,
    fds_at_hold_start: Option<FdSnapshot>,
    fds_after_warmup: Option<FdSnapshot>,
    fds_after_later_paints_release: Option<FdSnapshot>,
    fds_after_gpu_drop: Option<FdSnapshot>,
    fds_after_immediate_close_drop: Option<FdSnapshot>,
    live_temp_imports_at_end: usize,
    live_in_use_slots_at_end: usize,
    live_retired_slots_at_end: usize,
    elapsed_ms: u64,
    failure_reason: Option<String>,
    assertions: Assertions,
}

struct HeldFrame {
    imported: ConsumerImportedImage,
    initial_inspection: FrameInspection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnsupportedCause {
    Sync,
    LayoutOrModifier,
}

struct MainRunState {
    opts: Options,
    url: CefString,
    producer: Option<GpuFrameProducer>,
    consumer: Option<GpuFrameConsumer>,
    dom_ready: bool,
    closing: bool,
    finished: bool,
    failure: Option<String>,
    unsupported_cause: Option<UnsupportedCause>,
    observed_cef: Option<ObservedCefMetadata>,
    owned_layout: Option<FrameLayout>,
    software_paints: u64,
    accelerated_paints: u64,
    successful_copies: u64,
    later_paints_after_hold: u64,
    source_sync_pending: u64,
    source_sync_signaled: u64,
    copy_wait_us: Vec<u64>,
    callback_total_us: Vec<u64>,
    held: Option<HeldFrame>,
    held_initial_inspection: Option<FrameInspection>,
    held_final_inspection: Option<FrameInspection>,
    held_immutable: Option<bool>,
    sampled_later_inspections: usize,
    sampled_frame_numbers: Vec<u32>,
    latest_inspection: Option<FrameInspection>,
    all_samples_matched: bool,
    fds_at_hold_start: Option<FdSnapshot>,
    fds_after_warmup: Option<FdSnapshot>,
    fds_after_later_paints_release: Option<FdSnapshot>,
    fds_after_gpu_drop: Option<FdSnapshot>,
    live_temp_imports_at_end: usize,
    live_in_use_slots_at_end: usize,
    live_retired_slots_at_end: usize,
    browser_id: Option<i32>,
    // Immediate-close stress subtest state (runs inside the same CEF message loop).
    immediate_close_requested: u32,
    immediate_close_passed: u32,
    immediate_close_active_copied: bool,
    immediate_close_active_id: Option<i32>,
    immediate_close_producer: Option<GpuFrameProducer>,
}

impl MainRunState {
    fn fail(&mut self, msg: impl Into<String>, browser: Option<&Browser>) {
        if self.failure.is_none() {
            self.failure = Some(msg.into());
        }
        self.trigger_close(browser);
    }

    fn trigger_close(&mut self, browser: Option<&Browser>) {
        if self.closing {
            return;
        }
        self.closing = true;
        if let Some(browser) = browser {
            close_after_callback(browser.identifier());
        } else if let Some(id) = self.browser_id {
            close_after_callback(id);
        }
    }

    /// Runs STRICTLY AFTER `OnAcceleratedPaint` has returned to CEF.
    fn consume_after_callback(&mut self, browser_id: i32) {
        if self.closing || self.finished {
            return;
        }
        if !self.dom_ready {
            return;
        }

        // Phase A: Acquire and hold the first verified owned frame.
        if self.held.is_none() {
            let export = match self
                .producer
                .as_mut()
                .expect("producer active")
                .acquire_latest_ready()
            {
                Ok(Some(exp)) => exp,
                Ok(None) => return,
                Err(e) => {
                    self.fail(format!("acquire_latest_ready failed: {e}"), None);
                    return;
                }
            };
            let generation = export.pool_generation;
            let slot = export.slot_index;
            let mut imported = match self
                .consumer
                .as_mut()
                .expect("consumer active")
                .import_owned_frame(export)
            {
                Ok(img) => img,
                Err(e) => {
                    let _ = self
                        .producer
                        .as_mut()
                        .expect("producer active")
                        .release_slot(generation, slot);
                    self.fail(format!("consumer import failed: {e}"), None);
                    return;
                }
            };
            let pixels = match self
                .consumer
                .as_mut()
                .expect("consumer active")
                .readback_bgra(&mut imported)
            {
                Ok(px) => px,
                Err(e) => {
                    self.consumer
                        .as_mut()
                        .expect("consumer active")
                        .destroy_imported(imported);
                    let _ = self
                        .producer
                        .as_mut()
                        .expect("producer active")
                        .release_slot(generation, slot);
                    self.fail(format!("consumer readback failed: {e}"), None);
                    return;
                }
            };
            let inspection =
                inspect_bgra_frame(&pixels, imported.layout.width, imported.layout.height);
            // Wait until the fixture's canvas has actually painted frame >= 1.
            if inspection.decoded_frame_number.is_none() || !inspection.corners_ok {
                self.consumer
                    .as_mut()
                    .expect("consumer active")
                    .destroy_imported(imported);
                let _ = self
                    .producer
                    .as_mut()
                    .expect("producer active")
                    .release_slot(generation, slot);
                if self.accelerated_paints > 30 {
                    self.fail(
                        format!(
                            "fixture signature did not render after {} accelerated paints: {:?}",
                            self.accelerated_paints, inspection
                        ),
                        None,
                    );
                }
                return;
            }
            if let Some(num) = inspection.decoded_frame_number {
                self.sampled_frame_numbers.push(num);
            }
            self.latest_inspection = Some(inspection.clone());
            self.held_initial_inspection = Some(inspection.clone());
            self.held = Some(HeldFrame {
                imported,
                initial_inspection: inspection,
            });
            self.fds_at_hold_start = open_fd_snapshot().ok();
            return;
        }

        // Phase B: Hold that owned slot untouched while `target_later_paints`
        // arrive and cycle through the remaining slots.
        let count = self.later_paints_after_hold;
        let target = self.opts.target_later_paints;
        let warmup_at = target.clamp(1, 100);
        if self.fds_after_warmup.is_none() && count >= warmup_at {
            self.fds_after_warmup = open_fd_snapshot().ok();
        }
        let should_sample = count > 0
            && (count <= 5
                || count == 10
                || count == 25
                || count.is_multiple_of(50)
                || count >= target);

        if should_sample {
            match self
                .producer
                .as_mut()
                .expect("producer active")
                .acquire_latest_ready()
            {
                Ok(Some(export)) => {
                    let generation = export.pool_generation;
                    let slot = export.slot_index;
                    let mut imported = match self
                        .consumer
                        .as_mut()
                        .expect("consumer active")
                        .import_owned_frame(export)
                    {
                        Ok(img) => img,
                        Err(e) => {
                            let _ = self
                                .producer
                                .as_mut()
                                .expect("producer active")
                                .release_slot(generation, slot);
                            self.fail(
                                format!("consumer import failed at paint +{count}: {e}"),
                                None,
                            );
                            return;
                        }
                    };
                    let pixels = match self
                        .consumer
                        .as_mut()
                        .expect("consumer active")
                        .readback_bgra(&mut imported)
                    {
                        Ok(px) => px,
                        Err(e) => {
                            self.consumer
                                .as_mut()
                                .expect("consumer active")
                                .destroy_imported(imported);
                            let _ = self
                                .producer
                                .as_mut()
                                .expect("producer active")
                                .release_slot(generation, slot);
                            self.fail(
                                format!("consumer readback failed at paint +{count}: {e}"),
                                None,
                            );
                            return;
                        }
                    };
                    let inspection =
                        inspect_bgra_frame(&pixels, imported.layout.width, imported.layout.height);
                    self.consumer
                        .as_mut()
                        .expect("consumer active")
                        .destroy_imported(imported);
                    if let Err(e) = self
                        .producer
                        .as_mut()
                        .expect("producer active")
                        .release_slot(generation, slot)
                    {
                        self.fail(format!("release_slot failed: {e}"), None);
                        return;
                    }
                    self.sampled_later_inspections += 1;
                    let prev_max = self.sampled_frame_numbers.last().copied().unwrap_or(0);
                    let valid_sample = inspection.corners_ok
                        && inspection.alpha_ok
                        && inspection.mover_ok
                        && inspection
                            .decoded_frame_number
                            .is_some_and(|n| n >= prev_max);
                    if !valid_sample {
                        self.all_samples_matched = false;
                        self.fail(
                            format!(
                                "sampled frame at +{count} failed signature check (prev_max={prev_max}): {inspection:?}"
                            ),
                            None,
                        );
                        return;
                    }
                    if let Some(num) = inspection.decoded_frame_number {
                        self.sampled_frame_numbers.push(num);
                    }
                    self.latest_inspection = Some(inspection);
                }
                Ok(None) => {}
                Err(e) => {
                    self.fail(
                        format!("acquire_latest_ready failed at paint +{count}: {e}"),
                        None,
                    );
                    return;
                }
            }
        }

        // Phase C: After `target_later_paints` paints, re-read the HELD owned
        // GPU image from GPU memory and prove it is byte-for-byte unchanged!
        if count >= target {
            if let Some(mut held) = self.held.take() {
                let generation = held.imported.pool_generation;
                let slot = held.imported.slot_index;
                let reread_pixels = match self
                    .consumer
                    .as_mut()
                    .expect("consumer active")
                    .readback_bgra(&mut held.imported)
                {
                    Ok(px) => px,
                    Err(e) => {
                        self.consumer
                            .as_mut()
                            .expect("consumer active")
                            .destroy_imported(held.imported);
                        let _ = self
                            .producer
                            .as_mut()
                            .expect("producer active")
                            .release_slot(generation, slot);
                        self.fail(format!("held image final readback failed: {e}"), None);
                        return;
                    }
                };
                let final_insp = inspect_bgra_frame(
                    &reread_pixels,
                    held.imported.layout.width,
                    held.imported.layout.height,
                );
                let immutable = final_insp.frame_hash_fnv1a64
                    == held.initial_inspection.frame_hash_fnv1a64
                    && final_insp.decoded_frame_number
                        == held.initial_inspection.decoded_frame_number;

                self.consumer
                    .as_mut()
                    .expect("consumer active")
                    .destroy_imported(held.imported);
                let _ = self
                    .producer
                    .as_mut()
                    .expect("producer active")
                    .release_slot(generation, slot);
                self.fds_after_later_paints_release = open_fd_snapshot().ok();
                self.held_final_inspection = Some(final_insp);
                self.held_immutable = Some(immutable);
                self.finished = true;
            }
            self.browser_id = Some(browser_id);
            self.trigger_close(None);
        }
    }

    fn cleanup_main_gpu(&mut self) {
        if let Some(held) = self.held.take() {
            let generation = held.imported.pool_generation;
            let slot = held.imported.slot_index;
            if let Some(consumer) = self.consumer.as_mut() {
                consumer.destroy_imported(held.imported);
            }
            if let Some(producer) = self.producer.as_mut() {
                let _ = producer.release_slot(generation, slot);
            }
        }
        if let Some(producer) = self.producer.as_mut() {
            let stats = producer.resource_stats();
            self.live_temp_imports_at_end = stats.live_temp_source_imports;
            self.live_in_use_slots_at_end = stats.pool.in_use_slots;
            self.live_retired_slots_at_end = stats.live_retired_slot_images;
            producer.release_all_slots();
        }
        self.consumer.take();
        self.producer.take();
        self.fds_after_gpu_drop = open_fd_snapshot().ok();
    }
}

wrap_client! {
    struct OwnershipClient {
        state: Rc<RefCell<MainRunState>>,
    }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(OwnershipView::new(self.state.clone()))
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(OwnershipDisplay::new(self.state.clone()))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(MainLifetime::new(self.state.clone()))
        }
    }
}

wrap_display_handler! {
    struct OwnershipDisplay {
        state: Rc<RefCell<MainRunState>>,
    }
    impl DisplayHandler {
        fn on_title_change(&self, browser: Option<&mut Browser>, title: Option<&CefString>) {
            let Some(title) = title.map(ToString::to_string) else { return };
            if title == "omasium:gpu-ownership:ready" {
                let mut st = self.state.borrow_mut();
                st.dom_ready = true;
                if let Some(browser) = browser {
                    st.browser_id = Some(browser.identifier());
                    if let Some(host) = browser.host() {
                        host.invalidate(PaintElementType::VIEW);
                    }
                }
            }
        }
    }
}

wrap_render_handler! {
    struct OwnershipView {
        state: Rc<RefCell<MainRunState>>,
    }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let st = self.state.borrow();
                *rect = Rect {
                    width: st.opts.width,
                    height: st.opts.height,
                    ..Default::default()
                };
            }
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            kind: PaintElementType,
            _dirty: Option<&[Rect]>,
            _buffer: *const u8,
            _width: i32,
            _height: i32,
        ) {
            if kind == PaintElementType::VIEW {
                self.state.borrow_mut().software_paints += 1;
            }
        }

        fn on_accelerated_paint(
            &self,
            browser: Option<&mut Browser>,
            kind: PaintElementType,
            _dirty: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if kind != PaintElementType::VIEW {
                return;
            }
            let cb_start = Instant::now();
            let mut st = self.state.borrow_mut();
            if st.closing || st.finished {
                return;
            }
            st.accelerated_paints += 1;

            let Some(info) = info else {
                st.fail("OnAcceleratedPaint delivered null info", browser.as_deref());
                return;
            };

            let format_str = match info.format {
                ColorType::BGRA_8888 => "BGRA_8888",
                ColorType::RGBA_8888 => "RGBA_8888",
                _ => "UNKNOWN",
            };

            if st.observed_cef.is_none() {
                st.observed_cef = Some(ObservedCefMetadata {
                    format: format_str.into(),
                    plane_count: info.plane_count,
                    modifier: format!("0x{:016x}", info.modifier),
                    modifier_name: modifier_name(info.modifier),
                    coded_width: info.extra.coded_size.width,
                    coded_height: info.extra.coded_size.height,
                    visible_rect: [
                        info.extra.visible_rect.x,
                        info.extra.visible_rect.y,
                        info.extra.visible_rect.width,
                        info.extra.visible_rect.height,
                    ],
                    content_rect: [
                        info.extra.content_rect.x,
                        info.extra.content_rect.y,
                        info.extra.content_rect.width,
                        info.extra.content_rect.height,
                    ],
                    plane0_offset: info.planes[0].offset,
                    plane0_stride: info.planes[0].stride,
                    plane0_reported_size: info.planes[0].size,
                    has_capture_counter: info.extra.has_capture_counter != 0,
                });
            }

            let pixel_format = match info.format {
                ColorType::BGRA_8888 => PixelFormat::Bgra8888,
                other => {
                    st.unsupported_cause = Some(UnsupportedCause::LayoutOrModifier);
                    st.fail(
                        format!("unsupported CEF color format: {other:?}"),
                        browser.as_deref(),
                    );
                    return;
                }
            };

            let coded_w = match u32::try_from(info.extra.coded_size.width) {
                Ok(v) if v > 0 => v,
                _ => {
                    st.fail(
                        format!("invalid coded_size width: {}", info.extra.coded_size.width),
                        browser.as_deref(),
                    );
                    return;
                }
            };
            let coded_h = match u32::try_from(info.extra.coded_size.height) {
                Ok(v) if v > 0 => v,
                _ => {
                    st.fail(
                        format!("invalid coded_size height: {}", info.extra.coded_size.height),
                        browser.as_deref(),
                    );
                    return;
                }
            };
            let vis = match (
                u32::try_from(info.extra.visible_rect.x),
                u32::try_from(info.extra.visible_rect.y),
                u32::try_from(info.extra.visible_rect.width),
                u32::try_from(info.extra.visible_rect.height),
            ) {
                (Ok(x), Ok(y), Ok(w), Ok(h)) if w > 0 && h > 0 => CropRect {
                    x,
                    y,
                    width: w,
                    height: h,
                },
                _ => {
                    st.fail(
                        format!("invalid visible_rect: {:?}", info.extra.visible_rect),
                        browser.as_deref(),
                    );
                    return;
                }
            };

            let mut extra_planes = [None; 3];
            let n = info.plane_count.clamp(0, info.planes.len() as i32) as usize;
            for idx in 1..n.min(4) {
                let p = &info.planes[idx];
                extra_planes[idx - 1] = Some(BorrowedDmaBufPlane {
                    fd: p.fd,
                    offset: p.offset,
                    stride: p.stride,
                    size: p.size,
                });
            }
            let borrowed = BorrowedDmaBufFrame {
                format: pixel_format,
                coded_width: coded_w,
                coded_height: coded_h,
                visible_rect: vis,
                modifier: info.modifier,
                plane_count: info.plane_count,
                plane: BorrowedDmaBufPlane {
                    fd: info.planes[0].fd,
                    offset: info.planes[0].offset,
                    stride: info.planes[0].stride,
                    size: info.planes[0].size,
                },
                extra_planes,
            };

            let copy_res = st
                .producer
                .as_mut()
                .expect("producer active")
                .copy_from_borrowed(&borrowed);
            match copy_res {
                Ok(published) => {
                    st.successful_copies += 1;
                    st.owned_layout = Some(published.layout);
                    st.copy_wait_us.push(published.copy_wait_us);
                    if published.source_sync_was_pending {
                        st.source_sync_pending += 1;
                    } else {
                        st.source_sync_signaled += 1;
                    }
                    if st.held.is_some() {
                        st.later_paints_after_hold += 1;
                    }
                }
                Err(e) => {
                    match &e {
                        GpuError::UnsupportedSync(_) => {
                            st.unsupported_cause = Some(UnsupportedCause::Sync);
                        }
                        GpuError::UnsupportedModifier { .. }
                        | GpuError::UnsupportedPlaneCount { .. }
                        | GpuError::UnsupportedFormat(_) => {
                            st.unsupported_cause = Some(UnsupportedCause::LayoutOrModifier);
                        }
                        _ => {}
                    }
                    st.fail(
                        format!("GPU producer failed closed inside OnAcceleratedPaint: {e}"),
                        browser.as_deref(),
                    );
                    return;
                }
            }

            st.callback_total_us.push(cb_start.elapsed().as_micros() as u64);

            // Schedule consumer inspection strictly AFTER this callback returns
            // CEF's borrowed DMA-BUF back to Chromium.
            if let Some(browser) = browser {
                let id = browser.identifier();
                st.browser_id = Some(id);
                let mut task = PostCallbackConsume::new(self.state.clone(), id);
                let _ = post_task(ThreadId::UI, Some(&mut task));
            }
        }
    }
}

wrap_task! {
    struct PostCallbackConsume {
        state: Rc<RefCell<MainRunState>>,
        browser_id: i32,
    }
    impl Task {
        fn execute(&self) {
            self.state.borrow_mut().consume_after_callback(self.browser_id);
        }
    }
}

wrap_life_span_handler! {
    struct MainLifetime {
        state: Rc<RefCell<MainRunState>>,
    }
    impl LifeSpanHandler {
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            let should_run_immediate_close = {
                let mut st = self.state.borrow_mut();
                st.cleanup_main_gpu();
                st.immediate_close_requested > 0 && st.accelerated_paints > 0 && st.failure.is_none()
            };
            if should_run_immediate_close {
                let mut task = StartImmediateCloseTask::new(self.state.clone());
                if post_task(ThreadId::UI, Some(&mut task)) == 0 {
                    quit_message_loop();
                }
            } else {
                quit_message_loop();
            }
        }
    }
}

// --- Immediate-close stress subtest (runs sequentially in the SAME CEF message loop) ---

wrap_task! {
    struct StartImmediateCloseTask {
        state: Rc<RefCell<MainRunState>>,
    }
    impl Task {
        fn execute(&self) {
            let url = {
                let mut st = self.state.borrow_mut();
                st.immediate_close_active_copied = false;
                st.immediate_close_active_id = None;
                if st.immediate_close_producer.is_none() {
                    match GpuFrameProducer::new(POOL_SLOTS) {
                        Ok(p) => st.immediate_close_producer = Some(p),
                        Err(e) => {
                            st.failure = Some(format!("immediate-close producer init failed: {e}"));
                            quit_message_loop();
                            return;
                        }
                    }
                }
                st.url.clone()
            };

            let mut client = ImmediateCloseClient::new(self.state.clone());
            let mut window_info = WindowInfo::default().set_as_windowless(0);
            window_info.shared_texture_enabled = 1;
            let settings = BrowserSettings {
                windowless_frame_rate: 60,
                background_color: 0,
                ..Default::default()
            };
            let Some(browser) = browser_host_create_browser_sync(
                Some(&window_info),
                Some(&mut client),
                Some(&url),
                Some(&settings),
                None,
                None,
            ) else {
                self.state.borrow_mut().failure =
                    Some("could not create immediate-close browser".into());
                quit_message_loop();
                return;
            };
            let id = browser.identifier();
            self.state.borrow_mut().immediate_close_active_id = Some(id);
            let mut deadline = CloseBrowserTask::new(id);
            if post_delayed_task(ThreadId::UI, Some(&mut deadline), 10_000) == 0
                && let Some(host) = browser.host()
            {
                host.close_browser(1);
            }
        }
    }
}

wrap_client! {
    struct ImmediateCloseClient { state: Rc<RefCell<MainRunState>> }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(ImmediateCloseView::new(self.state.clone()))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(ImmediateCloseLifetime::new(self.state.clone()))
        }
    }
}

wrap_render_handler! {
    struct ImmediateCloseView { state: Rc<RefCell<MainRunState>> }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let st = self.state.borrow();
                *rect = Rect {
                    width: st.opts.width,
                    height: st.opts.height,
                    ..Default::default()
                };
            }
        }
        fn on_accelerated_paint(
            &self,
            browser: Option<&mut Browser>,
            kind: PaintElementType,
            _dirty: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if kind != PaintElementType::VIEW {
                return;
            }
            let mut st = self.state.borrow_mut();
            if st.immediate_close_active_copied || st.failure.is_some() {
                return;
            }
            let Some(info) = info else {
                st.failure = Some("null AcceleratedPaintInfo in immediate-close test".into());
                if let Some(b) = browser {
                    close_after_callback(b.identifier());
                }
                return;
            };
            let mut extra_planes = [None; 3];
            let n = info.plane_count.clamp(0, info.planes.len() as i32) as usize;
            for idx in 1..n.min(4) {
                let p = &info.planes[idx];
                extra_planes[idx - 1] = Some(BorrowedDmaBufPlane {
                    fd: p.fd,
                    offset: p.offset,
                    stride: p.stride,
                    size: p.size,
                });
            }
            let borrowed = BorrowedDmaBufFrame {
                format: PixelFormat::Bgra8888,
                coded_width: info.extra.coded_size.width.max(0) as u32,
                coded_height: info.extra.coded_size.height.max(0) as u32,
                visible_rect: CropRect {
                    x: info.extra.visible_rect.x.max(0) as u32,
                    y: info.extra.visible_rect.y.max(0) as u32,
                    width: info.extra.visible_rect.width.max(0) as u32,
                    height: info.extra.visible_rect.height.max(0) as u32,
                },
                modifier: info.modifier,
                plane_count: info.plane_count,
                plane: BorrowedDmaBufPlane {
                    fd: info.planes[0].fd,
                    offset: info.planes[0].offset,
                    stride: info.planes[0].stride,
                    size: info.planes[0].size,
                },
                extra_planes,
            };
            match st
                .immediate_close_producer
                .as_mut()
                .expect("immediate-close producer active")
                .copy_from_borrowed(&borrowed)
            {
                Ok(_) => {
                    st.immediate_close_active_copied = true;
                }
                Err(e) => {
                    st.failure = Some(format!("immediate-close copy error: {e}"));
                }
            }
            // Immediately close right after the first accelerated paint returns.
            if let Some(b) = browser {
                close_after_callback(b.identifier());
            }
        }
    }
}

wrap_life_span_handler! {
    struct ImmediateCloseLifetime { state: Rc<RefCell<MainRunState>> }
    impl LifeSpanHandler {
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            let next_iter = {
                let mut st = self.state.borrow_mut();
                if st.immediate_close_active_copied && st.failure.is_none() {
                    st.immediate_close_passed += 1;
                } else if st.failure.is_none() {
                    st.failure = Some(format!(
                        "immediate-close iteration {} closed without accelerated paint",
                        st.immediate_close_passed
                    ));
                }
                if st.failure.is_none()
                    && st.immediate_close_passed < st.immediate_close_requested
                {
                    true
                } else {
                    if let Some(mut prod) = st.immediate_close_producer.take() {
                        prod.release_all_slots();
                    }
                    false
                }
            };
            if next_iter {
                let mut task = StartImmediateCloseTask::new(self.state.clone());
                if post_task(ThreadId::UI, Some(&mut task)) == 0 {
                    quit_message_loop();
                }
            } else {
                quit_message_loop();
            }
        }
    }
}

wrap_task! {
    struct CloseBrowserTask { id: i32 }
    impl Task {
        fn execute(&self) {
            if let Some(host) =
                browser_host_get_browser_by_identifier(self.id).and_then(|b| b.host())
            {
                host.close_browser(1);
            }
        }
    }
}

fn close_after_callback(id: i32) {
    let _ = post_task(ThreadId::UI, Some(&mut CloseBrowserTask::new(id)));
}

pub fn run() -> Result<()> {
    let opts = Options::from_env()?;
    let run_start = Instant::now();
    let fds_before_gpu_init = open_fd_snapshot().ok();

    let producer = GpuFrameProducer::new(POOL_SLOTS)
        .context("failed to initialize hardware Vulkan GPU producer")?;
    let producer_device = producer.device_identity().clone();
    let supported_modifiers = producer.query_single_plane_modifiers();
    let consumer = GpuFrameConsumer::new_matching(&producer_device)
        .context("failed to initialize independent consumer Vulkan device")?;
    let consumer_uuid_matched =
        consumer.device_identity().device_uuid == producer_device.device_uuid;

    let data = CefString::from(&base64_encode(Some(FIXTURE_HTML)));
    let url = CefString::from(format!("data:text/html;charset=utf-8;base64,{data}").as_str());
    let immediate_close_requested = if opts.run_immediate_close {
        IMMEDIATE_CLOSE_ITERATIONS
    } else {
        0
    };

    let state = Rc::new(RefCell::new(MainRunState {
        opts: opts.clone(),
        url: url.clone(),
        producer: Some(producer),
        consumer: Some(consumer),
        dom_ready: false,
        closing: false,
        finished: false,
        failure: None,
        unsupported_cause: None,
        observed_cef: None,
        owned_layout: None,
        software_paints: 0,
        accelerated_paints: 0,
        successful_copies: 0,
        later_paints_after_hold: 0,
        source_sync_pending: 0,
        source_sync_signaled: 0,
        copy_wait_us: Vec::new(),
        callback_total_us: Vec::new(),
        held: None,
        held_initial_inspection: None,
        held_final_inspection: None,
        held_immutable: None,
        sampled_later_inspections: 0,
        sampled_frame_numbers: Vec::new(),
        latest_inspection: None,
        all_samples_matched: true,
        fds_at_hold_start: None,
        fds_after_warmup: None,
        fds_after_later_paints_release: None,
        fds_after_gpu_drop: None,
        live_temp_imports_at_end: 0,
        live_in_use_slots_at_end: 0,
        live_retired_slots_at_end: 0,
        browser_id: None,
        immediate_close_requested,
        immediate_close_passed: 0,
        immediate_close_active_copied: false,
        immediate_close_active_id: None,
        immediate_close_producer: None,
    }));

    {
        let mut client = OwnershipClient::new(state.clone());
        let mut window_info = WindowInfo::default().set_as_windowless(0);
        window_info.shared_texture_enabled = 1;
        let settings = BrowserSettings {
            windowless_frame_rate: 120,
            background_color: 0,
            ..Default::default()
        };

        let browser = browser_host_create_browser_sync(
            Some(&window_info),
            Some(&mut client),
            Some(&url),
            Some(&settings),
            None,
            None,
        )
        .context("could not create accelerated verification browser")?;

        let mut deadline = CloseBrowserTask::new(browser.identifier());
        if post_delayed_task(
            ThreadId::UI,
            Some(&mut deadline),
            (opts.deadline_secs * 1_000) as i64,
        ) == 0
        {
            browser
                .host()
                .context("missing verification browser host")?
                .close_browser(1);
        }

        // Drop `browser` handle before `run_message_loop` returns so CEF does
        // not retain an extra browser reference across shutdown.
        drop(browser);
        run_message_loop();
    }

    let mut st = state.borrow_mut();
    if st.producer.is_some() || st.consumer.is_some() {
        st.cleanup_main_gpu();
    }
    if let Some(mut prod) = st.immediate_close_producer.take() {
        prod.release_all_slots();
    }
    let fds_after_immediate_close_drop = open_fd_snapshot().ok();

    let mut failure_reason = st.failure.take();
    let accelerated_callback = if st.accelerated_paints > 0 {
        Status::Pass
    } else {
        if failure_reason.is_none() {
            failure_reason = Some(format!(
                "no OnAcceleratedPaint callbacks received (software_paints={})",
                st.software_paints
            ));
        }
        Status::Fail
    };

    let layout_validation = if st.successful_copies > 0 {
        Status::Pass
    } else if st.accelerated_paints == 0 {
        Status::Untested
    } else if st.unsupported_cause == Some(UnsupportedCause::LayoutOrModifier) {
        Status::Unsupported
    } else {
        Status::Fail
    };

    let source_sync = if st.successful_copies > 0 && producer_device.sync_fd_importable {
        Status::Pass
    } else if st.accelerated_paints == 0 {
        Status::Untested
    } else if st.unsupported_cause == Some(UnsupportedCause::Sync) {
        Status::Unsupported
    } else {
        Status::Fail
    };

    let gpu_import_and_copy = if st.successful_copies > 0 {
        Status::Pass
    } else if st.accelerated_paints == 0 {
        Status::Untested
    } else if st.unsupported_cause.is_some() {
        Status::Unsupported
    } else {
        Status::Fail
    };

    let consumer_import_and_channel_order = match st.held_initial_inspection.as_ref() {
        Some(insp) if consumer_uuid_matched && insp.corners_ok && st.all_samples_matched => {
            Status::Pass
        }
        Some(_) => Status::Fail,
        None => Status::Untested,
    };

    let asymmetric_corners = match st.held_initial_inspection.as_ref() {
        Some(insp) if insp.corners_ok && st.all_samples_matched => Status::Pass,
        Some(_) => Status::Fail,
        None => Status::Untested,
    };

    let alpha_preservation = match st.held_initial_inspection.as_ref() {
        Some(insp) if insp.alpha_ok && st.all_samples_matched => Status::Pass,
        Some(_) => Status::Fail,
        None => Status::Untested,
    };

    let crop_handling = match (st.observed_cef.as_ref(), st.owned_layout.as_ref()) {
        (Some(cef), Some(owned))
            if cef.visible_rect[2] as u32 == owned.width
                && cef.visible_rect[3] as u32 == owned.height =>
        {
            Status::Pass
        }
        (Some(_), _) => Status::Fail,
        (None, _) => Status::Untested,
    };

    let moving_frame_signature = if st.sampled_frame_numbers.len() >= 2
        && st.sampled_frame_numbers.last() > st.sampled_frame_numbers.first()
        && st.all_samples_matched
    {
        Status::Pass
    } else if st.held_initial_inspection.is_none() {
        Status::Untested
    } else {
        Status::Fail
    };

    let held_frame_over_later_paints = match st.held_immutable {
        Some(true) if st.later_paints_after_hold >= opts.target_later_paints => Status::Pass,
        Some(_) => Status::Fail,
        None => {
            if failure_reason.is_none() && st.accelerated_paints > 0 {
                failure_reason = Some(format!(
                    "timed out before completing {} later paints while holding (completed {})",
                    opts.target_later_paints, st.later_paints_after_hold
                ));
            }
            if st.accelerated_paints == 0 {
                Status::Untested
            } else {
                Status::Fail
            }
        }
    };

    let immediate_close_stress = if !opts.run_immediate_close {
        Status::Untested
    } else if st.immediate_close_passed == st.immediate_close_requested {
        Status::Pass
    } else if st.accelerated_paints == 0 {
        Status::Untested
    } else {
        Status::Fail
    };

    let post_warmup_bounded = match (st.fds_after_warmup, st.fds_after_later_paints_release) {
        (Some(warm), Some(end)) => {
            // Bounded constant cap across 900+ post-warmup paints: Chromium's
            // OSR capturer keeps a small fixed ring of DMA-BUFs alongside our
            // 3 owned slots; any per-paint leak would grow by hundreds of FDs.
            end.dmabuf <= POOL_SLOTS + 12
                && end.sync_file <= POOL_SLOTS + 4
                && (end.total as isize - warm.total as isize) <= 16
        }
        _ => false,
    };
    let gpu_fds_returned_to_baseline = match (
        fds_before_gpu_init,
        st.fds_after_gpu_drop,
        fds_after_immediate_close_drop,
    ) {
        (Some(before), Some(after_main), Some(after_imm)) => {
            after_main.dmabuf <= before.dmabuf
                && after_main.sync_file <= before.sync_file
                && after_imm.dmabuf <= before.dmabuf
                && after_imm.sync_file <= before.sync_file
        }
        _ => false,
    };
    let resource_baseline_cleanup = if st.live_temp_imports_at_end == 0
        && st.live_in_use_slots_at_end == 0
        && st.live_retired_slots_at_end == 0
        && post_warmup_bounded
        && gpu_fds_returned_to_baseline
    {
        Status::Pass
    } else if st.accelerated_paints == 0 {
        Status::Untested
    } else {
        Status::Fail
    };

    let report = VerificationReport {
        requested_width: opts.width,
        requested_height: opts.height,
        target_later_paints: opts.target_later_paints,
        pool_slots: POOL_SLOTS,
        producer_device,
        consumer_device_uuid_matched: consumer_uuid_matched,
        supported_single_plane_modifiers: supported_modifiers,
        observed_cef_metadata: st.observed_cef.clone(),
        owned_slot_layout: st.owned_layout,
        software_paint_callbacks: st.software_paints,
        accelerated_paint_callbacks: st.accelerated_paints,
        successful_gpu_copies: st.successful_copies,
        later_paints_while_holding: st.later_paints_after_hold,
        source_sync_pending_count: st.source_sync_pending,
        source_sync_already_signaled_count: st.source_sync_signaled,
        copy_wait_timing: TimingSummary::from_samples(st.copy_wait_us.clone()),
        callback_total_timing: TimingSummary::from_samples(st.callback_total_us.clone()),
        held_initial_inspection: st.held_initial_inspection.clone(),
        held_final_inspection: st.held_final_inspection.clone(),
        sampled_later_inspections: st.sampled_later_inspections,
        sampled_frame_numbers: st.sampled_frame_numbers.clone(),
        latest_inspection: st.latest_inspection.clone(),
        immediate_close_iterations_passed: st.immediate_close_passed,
        immediate_close_iterations_requested: st.immediate_close_requested,
        fds_before_gpu_init,
        fds_at_hold_start: st.fds_at_hold_start,
        fds_after_warmup: st.fds_after_warmup,
        fds_after_later_paints_release: st.fds_after_later_paints_release,
        fds_after_gpu_drop: st.fds_after_gpu_drop,
        fds_after_immediate_close_drop,
        live_temp_imports_at_end: st.live_temp_imports_at_end,
        live_in_use_slots_at_end: st.live_in_use_slots_at_end,
        live_retired_slots_at_end: st.live_retired_slots_at_end,
        elapsed_ms: run_start.elapsed().as_millis() as u64,
        failure_reason: failure_reason.clone(),
        assertions: Assertions {
            accelerated_callback,
            layout_validation,
            source_sync,
            gpu_import_and_copy,
            consumer_import_and_channel_order,
            asymmetric_corners,
            alpha_preservation,
            crop_handling,
            moving_frame_signature,
            held_frame_over_later_paints,
            immediate_close_stress,
            resource_baseline_cleanup,
        },
    };
    drop(st);

    let json = serde_json::to_string_pretty(&report)?;
    if let Some(path) = &opts.json_out {
        fs::write(path, &json)
            .with_context(|| format!("failed to write report to {}", path.display()))?;
    }
    println!("OMASIUM_GPU_OWNERSHIP_REPORT_BEGIN");
    println!("{json}");
    println!("OMASIUM_GPU_OWNERSHIP_REPORT_END");

    let all_passed = matches!(
        (
            report.assertions.accelerated_callback,
            report.assertions.layout_validation,
            report.assertions.source_sync,
            report.assertions.gpu_import_and_copy,
            report.assertions.consumer_import_and_channel_order,
            report.assertions.asymmetric_corners,
            report.assertions.alpha_preservation,
            report.assertions.crop_handling,
            report.assertions.moving_frame_signature,
            report.assertions.held_frame_over_later_paints,
            report.assertions.resource_baseline_cleanup,
        ),
        (
            Status::Pass,
            Status::Pass,
            Status::Pass,
            Status::Pass,
            Status::Pass,
            Status::Pass,
            Status::Pass,
            Status::Pass,
            Status::Pass,
            Status::Pass,
            Status::Pass,
        )
    ) && (!opts.run_immediate_close
        || report.assertions.immediate_close_stress == Status::Pass);

    if !all_passed {
        bail!(
            "Phase 2.3 GPU ownership verification failed: {}",
            failure_reason.unwrap_or_else(|| "one or more assertions did not pass".into())
        );
    }
    Ok(())
}
