//! Isolated Phase 2.4 accelerated GPU frame producer bridge for `omasium-cef`.
//!
//! Connects Phase 2.3's [`GpuFrameProducer`] and CEF's `OnAcceleratedPaint`
//! into the private `SOCK_SEQPACKET` + `SCM_RIGHTS` [`FrameChannel`] consumed
//! by GPUI's `OwnedFrameConsumer`.
//!
//! Invariants:
//! - Fail closed on unsupported consumer capabilities, device UUID mismatch,
//!   missing common single-plane BGRA8888 modifiers, Vulkan/sync errors, or
//!   Chromium falling back to software `OnPaint` in accelerated mode.
//! - Transfer Omasium-owned DMA-BUF fds ONCE at pool allocation time; steady-
//!   state `FrameReady` packets transfer zero DMA-BUF descriptors and zero CPU
//!   pixel bytes.
//! - Transition producer slots `Ready -> InUse` before sending `FrameReady` and
//!   only recycle them upon receiving GPUI's GPU-completion-gated `SlotReleased`.
//! - Keep the `FrameChannel` sender non-blocking so frame congestion never
//!   stalls CEF's UI thread, control commands, or window close.

use std::io;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use cef::*;
use omasium::frame_channel::FrameChannel;
use omasium::frame_protocol::{
    ConsumerCapabilities, ConsumerMessage, DeviceIdentity, DocumentId, FramePublication,
    FrameSequence, GeometryRevision, ImageLayoutContract, MAX_SLOT_COUNT, POPUP_POOL_GEN_OFFSET,
    PixelFormat as WirePixelFormat, PoolAllocation, PoolGeneration, PoolRebuildReason,
    ProducerMessage, ProducerSync, SessionId, SinglePlaneLayout, SlotAllocationDescriptor,
    SlotIndex, SurfaceKind,
};
use omasium::geometry::LogicalRect;
use omasium::gpu::{
    BorrowedDmaBufFrame, BorrowedDmaBufPlane, CropRect, GpuDeviceIdentity, GpuError,
    GpuFrameProducer, PixelFormat as GpuPixelFormat,
};
use omasium::{FRAME_SESSION_ID_ENV, FRAME_SOCKET_FD_ENV, PageLayout};

fn gpu_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("OMASIUM_GPU_TRACE").is_some())
}

macro_rules! gpu_trace {
    ($($arg:tt)*) => {
        if gpu_trace_enabled() {
            eprintln!("omasium-gpu-trace: {}", format_args!($($arg)*));
        }
    };
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);

/// Outcome of initializing accelerated mode from inherited environment fds.
pub struct AcceleratedInit {
    pub producer: AcceleratedBridge,
    pub reader: Option<FrameChannel>,
}

/// Helper-side accelerated frame producer state owned by `live::Bridge` (under
/// a mutex, accessed only on the CEF UI thread except during final shutdown).
pub struct AcceleratedBridge {
    session: SessionId,
    channel: FrameChannel,
    producer: Option<GpuFrameProducer>,
    active_geometry: GeometryRevision,
    committed_document: u64,
    document_loaded: bool,
    invalidated_on_load: bool,
    commit_min_capture_counter: Option<u64>,
    last_capture_counter: Option<u64>,
    exported_pool_generation: Option<u64>,
    exported_pool_geometry: Option<GeometryRevision>,
    force_pool_rebuild: bool,
    exported_popup_pool_generation: Option<u64>,
    exported_popup_id: Option<u64>,
    force_popup_pool_rebuild: bool,
    throttled: bool,
    failed_closed: bool,
    channel_closed: bool,
    accelerated_paints: u64,
    published_frames: u64,
    skipped_sequence: u64,
    consecutive_oom_paints: u32,
}

impl AcceleratedBridge {
    /// Opens the inherited private `FrameChannel` if GPUI launched `omasium-cef`
    /// in accelerated mode (`OMASIUM_FRAME_SOCKET_FD`), performs the capability
    /// handshake, and initializes a matching hardware [`GpuFrameProducer`].
    ///
    /// Returns `Ok(None)` when running in normal software mode.
    pub fn try_init_from_env() -> Result<Option<AcceleratedInit>> {
        let Some((channel, session)) = open_inherited_frame_channel()? else {
            return Ok(None);
        };

        let mut bridge = Self {
            session,
            channel,
            producer: None,
            active_geometry: GeometryRevision(1),
            committed_document: 0,
            document_loaded: false,
            invalidated_on_load: false,
            commit_min_capture_counter: None,
            last_capture_counter: None,
            exported_pool_generation: None,
            exported_pool_geometry: None,
            force_pool_rebuild: false,
            exported_popup_pool_generation: None,
            exported_popup_id: None,
            force_popup_pool_rebuild: false,
            throttled: false,
            failed_closed: false,
            channel_closed: false,
            accelerated_paints: 0,
            published_frames: 0,
            skipped_sequence: 0,
            consecutive_oom_paints: 0,
        };

        let caps = match recv_initial_capabilities(&bridge.channel, HANDSHAKE_TIMEOUT) {
            Ok(caps) => caps,
            Err(reason) => {
                bridge.fail_closed(
                    reason,
                    vec!["Initial ConsumerCapabilities handshake failed".into()],
                );
                return Ok(Some(AcceleratedInit {
                    producer: bridge,
                    reader: None,
                }));
            }
        };

        bridge.configure_for_capabilities(&caps);

        if !bridge.failed_closed
            && let Some(reason) = chromium_gpu_disabled_reason()
        {
            let mut missing = caps.missing_guarantees;
            missing.push(reason.clone());
            bridge.fail_closed(reason, missing);
        }

        let reader = if !bridge.failed_closed {
            // Keep the socket description blocking for the dedicated reader
            // thread; the UI-thread sender uses per-call `MSG_DONTWAIT` via
            // `send_producer_nonblocking` so frame congestion never stalls CEF.
            Some(
                bridge
                    .channel
                    .try_clone()
                    .context("failed to clone frame channel for consumer reader")?,
            )
        } else {
            None
        };

        Ok(Some(AcceleratedInit {
            producer: bridge,
            reader,
        }))
    }

    /// True if hardware producer initialization succeeded and CEF should be
    /// created with `shared_texture_enabled = 1`.
    pub fn shared_texture_enabled(&self) -> bool {
        !self.failed_closed && self.producer.is_some()
    }

    /// Called when the main frame commits a new document in `OnLoadStart`.
    /// For local `omasium://` documents, gates publishing until load finishes
    /// so rapid local navigations cannot leak an in-flight Viz frame across
    /// origins. For network `http(s)://` pages, permits progressive painting as
    /// soon as a fresh capture arrives so slow network assets never stall paint.
    pub fn on_document_committed(&mut self, document: u64, is_local: bool) {
        gpu_trace!(
            "committed doc={} is_local={} last_counter={:?}",
            document,
            is_local,
            self.last_capture_counter
        );
        self.committed_document = document;
        self.document_loaded = !is_local;
        self.invalidated_on_load = false;
        self.commit_min_capture_counter = self.last_capture_counter;
        self.clear_popup_pool();
    }

    /// Called when the main frame finishes loading (`OnLoadEnd`) or settles
    /// (`OnLoadingStateChange(busy=false)`), requesting a fresh paint so the
    /// newly committed document renders immediately.
    pub fn on_document_loaded(&mut self, document: u64, browser: Option<&Browser>) {
        gpu_trace!(
            "loaded_event doc={} committed={} already_loaded={} last_counter={:?}",
            document,
            self.committed_document,
            self.invalidated_on_load,
            self.last_capture_counter
        );
        if document == 0 || document != self.committed_document || self.invalidated_on_load {
            return;
        }
        let was_gated = !self.document_loaded;
        self.document_loaded = true;
        self.invalidated_on_load = true;
        if self.shared_texture_enabled()
            && !self.throttled
            && let Some(host) = browser.and_then(|b| b.host())
        {
            if was_gated {
                self.commit_min_capture_counter = self.last_capture_counter;
            }
            host.invalidate(PaintElementType::VIEW);
        }
    }

    /// Called when a CEF popup widget shows or hides.
    pub fn on_popup_show(&mut self, visible: bool) {
        if visible {
            self.force_popup_pool_rebuild = true;
        } else {
            self.clear_popup_pool();
        }
    }

    /// Called when a CEF popup widget resizes.
    pub fn on_popup_size(&mut self) {
        self.force_popup_pool_rebuild = true;
    }

    fn clear_popup_pool(&mut self) {
        if let Some(pool_gen) = self.exported_popup_pool_generation.take()
            && !self.channel_closed
        {
            let _ = self
                .channel
                .send_producer_nonblocking(ProducerMessage::PoolDestroy {
                    session: self.session,
                    pool: PoolGeneration(pool_gen),
                });
        }
        self.exported_popup_id = None;
        self.force_popup_pool_rebuild = false;
        if let Some(producer) = self.producer.as_mut() {
            producer.release_all_popup_slots();
        }
    }

    /// Called on `Control::Resize(layout)` in lockstep with GPUI's monotonic
    /// `GeometryRevision` bump. Immediately releases idle producer slots and
    /// signals `PoolDestroy` so GPUI drops stale DMA-BUF imports before the
    /// resized pool allocates.
    pub fn on_resize(&mut self, revision: GeometryRevision) {
        self.active_geometry = revision;
        self.force_pool_rebuild = true;
        if let Some(pool_gen) = self.exported_pool_generation.take()
            && !self.channel_closed
        {
            let _ = self
                .channel
                .send_producer_nonblocking(ProducerMessage::PoolDestroy {
                    session: self.session,
                    pool: PoolGeneration(pool_gen),
                });
        }
        self.exported_pool_geometry = None;
        if let Some(producer) = self.producer.as_mut() {
            producer.retire_idle_slots();
        }
    }

    /// Called if Chromium invokes software `OnPaint` for the main view while
    /// accelerated mode was requested. Never masks failure with CPU pixels.
    pub fn on_unexpected_software_paint(&mut self) {
        if self.failed_closed || !self.shared_texture_enabled() || self.accelerated_paints > 0 {
            return;
        }
        self.fail_closed(
            "Chromium fell back to software OnPaint instead of OnAcceleratedPaint".into(),
            vec!["CEF shared_texture_enabled=1 did not deliver OnAcceleratedPaint".into()],
        );
    }

    /// Handles CEF's `RenderHandler::on_accelerated_paint` callback.
    ///
    /// Borrows CEF's DMA-BUF strictly for the duration of this call, copies it
    /// on the GPU into an Omasium-owned exportable slot with full source sync
    /// and copy completion before returning, and publishes the owned slot over
    /// the private `FrameChannel`.
    pub fn on_accelerated_paint(
        &mut self,
        kind: PaintElementType,
        info: Option<&AcceleratedPaintInfo>,
        layout: PageLayout,
        document: u64,
        popup: Option<(u64, LogicalRect)>,
    ) -> bool {
        if kind == PaintElementType::POPUP {
            self.on_accelerated_popup_paint(info, layout, document, popup);
            return false;
        }
        if kind != PaintElementType::VIEW {
            return false;
        }
        if self.failed_closed || self.channel_closed || self.throttled {
            return false;
        }
        if let Some(info) = info
            && info.extra.has_capture_counter != 0
        {
            self.last_capture_counter = Some(info.extra.capture_counter);
        }
        if document == 0 || document != self.committed_document || !self.document_loaded {
            gpu_trace!(
                "drop paint doc={} committed={} loaded={} counter={:?}",
                document,
                self.committed_document,
                self.document_loaded,
                self.last_capture_counter
            );
            return false;
        }
        let Some(info) = info else {
            self.fail_closed(
                "OnAcceleratedPaint delivered null AcceleratedPaintInfo".into(),
                vec!["Null AcceleratedPaintInfo from CEF".into()],
            );
            return false;
        };

        // Track CEF's capture counter to drop a duplicate pre-load frame.
        // Note: cross-origin navigations can recreate Chromium's capturer and
        // reset `capture_counter` to 0/1, so a lower counter indicates a fresh
        // capturer rather than a stale frame.
        if info.extra.has_capture_counter != 0 {
            let counter = info.extra.capture_counter;
            if let Some(min_counter) = self.commit_min_capture_counter {
                if counter == min_counter {
                    return false;
                }
                self.commit_min_capture_counter = None;
            }
        }

        self.accelerated_paints = self.accelerated_paints.saturating_add(1);

        if info.format != ColorType::BGRA_8888 {
            self.fail_closed(
                format!(
                    "Unsupported CEF accelerated color format ({})",
                    info.format.get_raw()
                ),
                vec!["Only single-plane BGRA_8888 accelerated frames are supported".into()],
            );
            return false;
        }

        let coded_width = info.extra.coded_size.width.max(0) as u32;
        let coded_height = info.extra.coded_size.height.max(0) as u32;
        let visible_rect =
            if info.extra.visible_rect.width > 0 && info.extra.visible_rect.height > 0 {
                CropRect {
                    x: info.extra.visible_rect.x.max(0) as u32,
                    y: info.extra.visible_rect.y.max(0) as u32,
                    width: info.extra.visible_rect.width as u32,
                    height: info.extra.visible_rect.height as u32,
                }
            } else {
                CropRect::full(coded_width, coded_height)
            };

        if !extent_matches_layout(visible_rect.width, visible_rect.height, layout) {
            // Drop stale-size frame from before a resize without failing closed.
            return false;
        }

        let borrowed = borrowed_frame_from_cef(info, coded_width, coded_height, visible_rect);

        let Some(producer) = self.producer.as_mut() else {
            return false;
        };

        // Ensure a fresh pool generation whenever geometry advanced or consumer
        // requested a rebuild so GPUI always receives a matching PoolAllocate.
        if self.force_pool_rebuild || self.exported_pool_geometry != Some(self.active_geometry) {
            producer.force_reallocate_pool();
            self.force_pool_rebuild = false;
        }

        let published = match producer.copy_from_borrowed(&borrowed) {
            Ok(frame) => {
                self.consecutive_oom_paints = 0;
                frame
            }
            Err(GpuError::PoolExhausted) => {
                let pool_gen = producer.pool_generation();
                self.skipped_sequence = self.skipped_sequence.saturating_add(1);
                gpu_trace!(
                    "pool_exhausted doc={} geom={} pool={} stats={:?}",
                    document,
                    self.active_geometry.0,
                    pool_gen,
                    producer.resource_stats().pool
                );
                if pool_gen > 0 {
                    let _ = self.channel.send_producer_nonblocking(
                        ProducerMessage::ProducerCongested {
                            session: self.session,
                            document: DocumentId(document),
                            geometry: self.active_geometry,
                            surface: SurfaceKind::MainPage,
                            pool: PoolGeneration(pool_gen),
                            skipped_sequence: FrameSequence(self.skipped_sequence),
                        },
                    );
                }
                return false;
            }
            Err(GpuError::Vulkan { op, code })
                if (code == -2 || code == -1) && self.consecutive_oom_paints < 8 =>
            {
                // Transient VK_ERROR_OUT_OF_DEVICE_MEMORY (-2) /
                // VK_ERROR_OUT_OF_HOST_MEMORY (-1) during a resize race while
                // GPUI is still releasing the old retained surface: ask GPUI to
                // release retained memory and retry on the next paint instead
                // of permanently failing closed on the first hiccup.
                self.consecutive_oom_paints += 1;
                self.force_pool_rebuild = true;
                self.skipped_sequence = self.skipped_sequence.saturating_add(1);
                let pool_gen = producer.pool_generation();
                gpu_trace!(
                    "transient_oom attempt={} op={op} code={code} doc={} geom={}",
                    self.consecutive_oom_paints,
                    document,
                    self.active_geometry.0
                );
                let _ =
                    self.channel
                        .send_producer_nonblocking(ProducerMessage::ProducerCongested {
                            session: self.session,
                            document: DocumentId(document),
                            geometry: self.active_geometry,
                            surface: SurfaceKind::MainPage,
                            pool: PoolGeneration(pool_gen),
                            skipped_sequence: FrameSequence(self.skipped_sequence),
                        });
                return true;
            }
            Err(err) => {
                gpu_trace!("copy_err={err}");
                self.fail_closed(
                    format!("GPU producer failed closed inside OnAcceleratedPaint: {err}"),
                    vec![err.to_string()],
                );
                return false;
            }
        };

        // Transfer Omasium-owned DMA-BUF descriptors ONCE per pool generation.
        if self.exported_pool_generation != Some(published.pool_generation)
            || self.exported_pool_geometry != Some(self.active_geometry)
        {
            let alloc = match build_pool_allocation(
                producer,
                self.session,
                self.active_geometry,
                SurfaceKind::MainPage,
            ) {
                Ok(alloc) => alloc,
                Err(err) => {
                    self.fail_closed(
                        format!("Failed to export owned GPU slot pool: {err}"),
                        vec![err.to_string()],
                    );
                    return false;
                }
            };
            match self
                .channel
                .send_producer_nonblocking(ProducerMessage::PoolAllocate(alloc))
            {
                Ok(()) => {
                    self.exported_pool_generation = Some(published.pool_generation);
                    self.exported_pool_geometry = Some(self.active_geometry);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    // Leave exported_pool_generation unset so the next paint retries
                    // without stalling CEF's UI thread.
                    return false;
                }
                Err(_) => {
                    self.channel_closed = true;
                    return false;
                }
            }
        }

        // Transition slot Ready -> InUse BEFORE sending FrameReady so the
        // producer cannot overwrite this slot until GPUI sends SlotReleased.
        let (seq, _ready_sync_fd) =
            match producer.mark_slot_in_use(published.pool_generation, published.slot_index) {
                Ok(res) => res,
                Err(err) => {
                    self.fail_closed(
                        format!("Failed to transition owned GPU slot to InUse: {err}"),
                        vec![err.to_string()],
                    );
                    return false;
                }
            };

        // `GpuFrameProducer::copy_from_borrowed` already waited for GPU copy
        // completion (`vkWaitForFences`) before returning, so steady-state
        // `FrameReady` carries zero descriptors and `ProducerCompleted`.
        let frame_msg = ProducerMessage::FrameReady(FramePublication {
            session: self.session,
            document: DocumentId(document),
            geometry: self.active_geometry,
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(published.pool_generation),
            slot: SlotIndex(published.slot_index as u32),
            sequence: FrameSequence(seq),
            width: published.layout.width,
            height: published.layout.height,
            sync: ProducerSync::ProducerCompleted,
        });

        match self.channel.send_producer_nonblocking(frame_msg) {
            Ok(()) => {
                self.published_frames = self.published_frames.saturating_add(1);
                gpu_trace!(
                    "published doc={} geom={} pool={} slot={} seq={} copy_us={}",
                    document,
                    self.active_geometry.0,
                    published.pool_generation,
                    published.slot_index,
                    seq,
                    published.copy_wait_us
                );
            }
            Err(err) => {
                gpu_trace!("send_frame_err={err}");
                // Immediately reclaim slot so a transient WouldBlock or disconnect
                // never strands GPU pool capacity.
                let _ = producer.release_slot(published.pool_generation, published.slot_index);
                if err.kind() != io::ErrorKind::WouldBlock {
                    self.channel_closed = true;
                }
            }
        }
        false
    }

    fn on_accelerated_popup_paint(
        &mut self,
        info: Option<&AcceleratedPaintInfo>,
        layout: PageLayout,
        document: u64,
        popup: Option<(u64, LogicalRect)>,
    ) {
        if self.failed_closed || self.channel_closed || self.throttled || document == 0 {
            return;
        }
        if document != self.committed_document {
            return;
        }
        let Some((popup_id, rect)) = popup else {
            return;
        };
        let Some(info) = info else {
            return;
        };
        if info.format != ColorType::BGRA_8888 {
            return;
        }
        let coded_width = info.extra.coded_size.width.max(0) as u32;
        let coded_height = info.extra.coded_size.height.max(0) as u32;
        let visible_rect =
            if info.extra.visible_rect.width > 0 && info.extra.visible_rect.height > 0 {
                CropRect {
                    x: info.extra.visible_rect.x.max(0) as u32,
                    y: info.extra.visible_rect.y.max(0) as u32,
                    width: info.extra.visible_rect.width as u32,
                    height: info.extra.visible_rect.height as u32,
                }
            } else {
                CropRect::full(coded_width, coded_height)
            };
        let expected = omasium::expected_pixels(rect.width, rect.height, layout.scale);
        let matches_logical =
            (visible_rect.width, visible_rect.height) == (rect.width as u32, rect.height as u32);
        let matches_scaled = visible_rect.width.abs_diff(expected.0) <= 1
            && visible_rect.height.abs_diff(expected.1) <= 1;
        if !matches_logical && !matches_scaled {
            return;
        }

        let borrowed = borrowed_frame_from_cef(info, coded_width, coded_height, visible_rect);
        let Some(producer) = self.producer.as_mut() else {
            return;
        };
        if self.force_popup_pool_rebuild || self.exported_popup_id != Some(popup_id) {
            producer.force_reallocate_popup_pool();
            self.force_popup_pool_rebuild = false;
        }
        let published = match producer.copy_popup_from_borrowed(&borrowed) {
            Ok(frame) => frame,
            Err(GpuError::PoolExhausted) => return,
            Err(err) => {
                gpu_trace!("popup_copy_err={err}");
                return;
            }
        };
        let popup_geom = GeometryRevision(popup_id);
        if self.exported_popup_pool_generation != Some(published.pool_generation)
            || self.exported_popup_id != Some(popup_id)
        {
            let Ok(alloc) = build_popup_pool_allocation(producer, self.session, popup_geom) else {
                return;
            };
            match self
                .channel
                .send_producer_nonblocking(ProducerMessage::PoolAllocate(alloc))
            {
                Ok(()) => {
                    self.exported_popup_pool_generation = Some(published.pool_generation);
                    self.exported_popup_id = Some(popup_id);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.channel_closed = true;
                    return;
                }
            }
        }
        let Ok((seq, _)) =
            producer.mark_popup_slot_in_use(published.pool_generation, published.slot_index)
        else {
            return;
        };
        let frame_msg = ProducerMessage::FrameReady(FramePublication {
            session: self.session,
            document: DocumentId(document),
            geometry: popup_geom,
            surface: SurfaceKind::Popup,
            pool: PoolGeneration(published.pool_generation),
            slot: SlotIndex(published.slot_index as u32),
            sequence: FrameSequence(seq),
            width: published.layout.width,
            height: published.layout.height,
            sync: ProducerSync::ProducerCompleted,
        });
        if let Err(err) = self.channel.send_producer_nonblocking(frame_msg) {
            let _ = producer.release_popup_slot(published.pool_generation, published.slot_index);
            if err.kind() != io::ErrorKind::WouldBlock {
                self.channel_closed = true;
            }
        }
    }

    /// Processes a consumer control message received on the private `FrameChannel`.
    pub fn handle_consumer_message(&mut self, message: ConsumerMessage, browser: Option<&Browser>) {
        gpu_trace!("consumer_msg={message:?}");
        match message {
            ConsumerMessage::SlotReleased {
                session,
                pool,
                slot,
                ..
            } => {
                if session != self.session {
                    return;
                }
                if let Some(producer) = self.producer.as_mut() {
                    if pool.0 > POPUP_POOL_GEN_OFFSET {
                        let _ = producer.release_popup_slot(pool.0, slot.0 as usize);
                    } else {
                        let _ = producer.release_slot(pool.0, slot.0 as usize);
                    }
                }
            }
            ConsumerMessage::RequestFreshFrame {
                session,
                geometry,
                surface,
                ..
            } => {
                if session != self.session {
                    return;
                }
                if surface == SurfaceKind::Popup {
                    if self.shared_texture_enabled()
                        && !self.throttled
                        && let Some(host) = browser.and_then(|b| b.host())
                    {
                        host.invalidate(PaintElementType::POPUP);
                    }
                    return;
                }
                if geometry > self.active_geometry {
                    self.active_geometry = geometry;
                    self.force_pool_rebuild = true;
                }
                if self.shared_texture_enabled()
                    && !self.throttled
                    && let Some(host) = browser.and_then(|b| b.host())
                {
                    host.invalidate(PaintElementType::VIEW);
                }
            }
            ConsumerMessage::RequestPoolRebuild {
                session,
                geometry,
                surface,
                reason,
            } => {
                if session != self.session {
                    return;
                }
                if surface == SurfaceKind::Popup {
                    self.clear_popup_pool();
                    self.force_popup_pool_rebuild = true;
                    if self.shared_texture_enabled()
                        && !self.throttled
                        && let Some(host) = browser.and_then(|b| b.host())
                    {
                        host.invalidate(PaintElementType::POPUP);
                    }
                    return;
                }
                if geometry > self.active_geometry {
                    self.active_geometry = geometry;
                }
                if matches!(
                    reason,
                    PoolRebuildReason::DeviceLost | PoolRebuildReason::ImportFailed
                ) {
                    if let Some(producer) = self.producer.as_mut() {
                        producer.release_all_slots();
                    }
                    self.exported_pool_generation = None;
                    self.exported_pool_geometry = None;
                }
                self.force_pool_rebuild = true;
                if self.shared_texture_enabled()
                    && !self.throttled
                    && let Some(host) = browser.and_then(|b| b.host())
                {
                    host.invalidate(PaintElementType::VIEW);
                }
            }
            ConsumerMessage::SetThrottled { session, throttled } => {
                if session != self.session || self.throttled == throttled {
                    return;
                }
                self.throttled = throttled;
                if let Some(host) = browser.and_then(|b| b.host()) {
                    host.was_hidden(i32::from(throttled));
                    if !throttled && self.shared_texture_enabled() {
                        host.invalidate(PaintElementType::VIEW);
                    }
                }
            }
            ConsumerMessage::Capabilities(caps) => {
                // Updated capabilities sent after GPUI device-loss recovery.
                self.exported_pool_generation = None;
                self.exported_pool_geometry = None;
                self.force_pool_rebuild = true;
                self.failed_closed = false;
                self.configure_for_capabilities(&caps);
                if self.shared_texture_enabled()
                    && !self.throttled
                    && let Some(host) = browser.and_then(|b| b.host())
                {
                    host.invalidate(PaintElementType::VIEW);
                }
            }
        }
    }

    /// Cleanly destroys all owned/retired GPU resources and shuts down the
    /// frame channel before `cef::shutdown()`.
    pub fn shutdown(&mut self) {
        self.clear_popup_pool();
        if let Some(pool_gen) = self.exported_pool_generation.take()
            && !self.channel_closed
        {
            let _ = self
                .channel
                .send_producer_nonblocking(ProducerMessage::PoolDestroy {
                    session: self.session,
                    pool: PoolGeneration(pool_gen),
                });
        }
        self.exported_pool_geometry = None;
        self.channel_closed = true;
        self.channel.shutdown();
        if let Some(mut producer) = self.producer.take() {
            producer.release_all_slots();
        }
    }

    fn configure_for_capabilities(&mut self, caps: &ConsumerCapabilities) {
        if !caps.supports_dmabuf_import() {
            let reason = caps
                .unavailable_reason()
                .unwrap_or_else(|| "GPUI consumer does not support DMA-BUF import".into());
            self.fail_closed(reason, caps.missing_guarantees.clone());
            return;
        }

        // Use up to MAX_SLOT_COUNT (4) owned slots when supported by the
        // consumer so sustained 120 Hz scrolling pipelines without starvation.
        let slot_count = (caps.max_slots as usize).clamp(1, MAX_SLOT_COUNT);
        let expected_uuid = caps.device_identity.map(|d| d.device_uuid);

        let needs_new_producer = match (&self.producer, expected_uuid) {
            (None, _) => true,
            (Some(prod), Some(uuid)) => prod.device_identity().device_uuid != uuid,
            (Some(_), None) => false,
        };

        if needs_new_producer {
            self.producer.take();
            match GpuFrameProducer::new_for_device(slot_count, expected_uuid) {
                Ok(producer) => self.producer = Some(producer),
                Err(err) => {
                    let mut missing = caps.missing_guarantees.clone();
                    missing.push(err.to_string());
                    self.fail_closed(
                        format!("Hardware Vulkan GPU producer unavailable: {err}"),
                        missing,
                    );
                    return;
                }
            }
        }

        let producer = self.producer.as_mut().expect("producer initialized");
        let consumer_mods: Vec<u64> = caps
            .supported_bgra8_modifiers
            .iter()
            .filter(|m| m.plane_count == 1 && m.sampled_importable)
            .map(|m| m.modifier)
            .collect();
        let common_mods: Vec<u64> = producer
            .query_single_plane_modifiers()
            .into_iter()
            .filter(|m| m.export_and_import_owned && consumer_mods.contains(&m.modifier))
            .map(|m| m.modifier)
            .collect();

        if common_mods.is_empty() {
            let mut missing = caps.missing_guarantees.clone();
            missing.push(
                "No common single-plane BGRA8888 DRM format modifier between helper producer and GPUI consumer"
                    .into(),
            );
            self.producer.take();
            self.fail_closed(
                "Producer and GPUI consumer share no compatible single-plane BGRA8888 DRM modifier"
                    .into(),
                missing,
            );
            return;
        }

        producer.set_allowed_modifiers(common_mods);
    }

    fn fail_closed(&mut self, reason: String, missing_guarantees: Vec<String>) {
        self.failed_closed = true;
        if let Some(mut producer) = self.producer.take() {
            producer.release_all_slots();
        }
        self.exported_pool_generation = None;
        self.exported_pool_geometry = None;
        if !self.channel_closed {
            let _ =
                self.channel
                    .send_producer_nonblocking(ProducerMessage::AcceleratedUnavailable {
                        session: self.session,
                        reason,
                        missing_guarantees,
                    });
        }
    }
}

impl Drop for AcceleratedBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn chromium_gpu_disabled_reason() -> Option<String> {
    let mut headless = false;
    let mut disable_gpu = false;
    for arg in std::env::args() {
        if arg == "--disable-gpu" {
            disable_gpu = true;
        } else if arg == "--ozone-platform=headless" {
            headless = true;
        }
    }
    if disable_gpu || headless {
        Some(
            "CEF helper is running without hardware Wayland GPU acceleration (--ozone-platform=headless / --disable-gpu)"
                .into(),
        )
    } else {
        None
    }
}

fn open_inherited_frame_channel() -> Result<Option<(FrameChannel, SessionId)>> {
    let Some(raw) = std::env::var_os(FRAME_SOCKET_FD_ENV) else {
        return Ok(None);
    };
    let fd: RawFd = raw
        .to_string_lossy()
        .parse()
        .context("invalid OMASIUM_FRAME_SOCKET_FD")?;
    ensure!(fd > 2, "invalid inherited frame socket fd {fd}");
    let session = std::env::var(FRAME_SESSION_ID_ENV)
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(SessionId)
        .unwrap_or(SessionId(1));
    // SAFETY: GPUI passed this newly duplicated, inheritable `SOCK_SEQPACKET`
    // descriptor solely to this helper process.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // Mark FD_CLOEXEC so Chromium's own subprocesses never inherit the frame channel.
    let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    Ok(Some((FrameChannel::from_owned_fd(owned), session)))
}

fn recv_initial_capabilities(
    channel: &FrameChannel,
    timeout: Duration,
) -> std::result::Result<ConsumerCapabilities, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Timed out waiting for GPUI ConsumerCapabilities handshake".into());
        }
        let mut pfd = libc::pollfd {
            fd: channel.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: `pfd` points to one valid `libc::pollfd` for `poll`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll on frame channel failed: {err}"));
        }
        if rc == 0 {
            return Err("Timed out waiting for GPUI ConsumerCapabilities handshake".into());
        }
        match channel.recv_consumer() {
            Ok(ConsumerMessage::Capabilities(caps)) => return Ok(caps),
            Ok(other) => {
                return Err(format!(
                    "Unexpected message before ConsumerCapabilities handshake: {other:?}"
                ));
            }
            Err(err) => return Err(format!("Failed reading ConsumerCapabilities: {err}")),
        }
    }
}

fn extent_matches_layout(width: u32, height: u32, layout: PageLayout) -> bool {
    layout.classify_paint(width, height).is_some()
        || (width.abs_diff(layout.expected_width) <= 1
            && height.abs_diff(layout.expected_height) <= 1)
}

fn borrowed_frame_from_cef(
    info: &AcceleratedPaintInfo,
    coded_width: u32,
    coded_height: u32,
    visible_rect: CropRect,
) -> BorrowedDmaBufFrame {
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
    BorrowedDmaBufFrame {
        format: GpuPixelFormat::Bgra8888,
        coded_width,
        coded_height,
        visible_rect,
        modifier: info.modifier,
        plane_count: info.plane_count,
        plane: BorrowedDmaBufPlane {
            fd: info.planes[0].fd,
            offset: info.planes[0].offset,
            stride: info.planes[0].stride,
            size: info.planes[0].size,
        },
        extra_planes,
    }
}

fn to_wire_device_identity(id: &GpuDeviceIdentity) -> DeviceIdentity {
    DeviceIdentity {
        vendor_id: id.vendor_id,
        device_id: id.device_id,
        device_uuid: id.device_uuid,
        driver_uuid: id.driver_uuid,
    }
}

fn build_pool_allocation(
    producer: &GpuFrameProducer,
    session: SessionId,
    geometry: GeometryRevision,
    surface: SurfaceKind,
) -> std::result::Result<PoolAllocation, GpuError> {
    let (pool_gen, exported) = producer.export_active_pool()?;
    let device = to_wire_device_identity(producer.device_identity());
    let slots = exported
        .into_iter()
        .map(|(desc, fd)| SlotAllocationDescriptor {
            slot: SlotIndex(desc.slot_index as u32),
            plane: SinglePlaneLayout {
                width: desc.layout.width,
                height: desc.layout.height,
                format: WirePixelFormat::Bgra8Unorm,
                drm_modifier: desc.layout.modifier,
                stride: desc.layout.stride,
                offset: desc.layout.offset,
                size_bytes: desc.layout.allocation_size,
                layout: ImageLayoutContract::General,
            },
            fd,
            extra_planes: Vec::new(),
        })
        .collect();
    Ok(PoolAllocation {
        session,
        geometry,
        surface,
        pool: PoolGeneration(pool_gen),
        device: Some(device),
        slots,
    })
}

fn build_popup_pool_allocation(
    producer: &GpuFrameProducer,
    session: SessionId,
    geometry: GeometryRevision,
) -> std::result::Result<PoolAllocation, GpuError> {
    let (pool_gen, exported) = producer.export_active_popup_pool()?;
    let device = to_wire_device_identity(producer.device_identity());
    let slots = exported
        .into_iter()
        .map(|(desc, fd)| SlotAllocationDescriptor {
            slot: SlotIndex(desc.slot_index as u32),
            plane: SinglePlaneLayout {
                width: desc.layout.width,
                height: desc.layout.height,
                format: WirePixelFormat::Bgra8Unorm,
                drm_modifier: desc.layout.modifier,
                stride: desc.layout.stride,
                offset: desc.layout.offset,
                size_bytes: desc.layout.allocation_size,
                layout: ImageLayoutContract::General,
            },
            fd,
            extra_planes: Vec::new(),
        })
        .collect();
    Ok(PoolAllocation {
        session,
        geometry,
        surface: SurfaceKind::Popup,
        pool: PoolGeneration(pool_gen),
        device: Some(device),
        slots,
    })
}
