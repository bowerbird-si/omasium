//! Narrow typed GPU frame consumer adapter bridging GPUI's patched
//! `ExternalSurfaceRegistry` and the bounded `SlotPool`.
//!
//! Application view code (`web.rs`, `main.rs`) interacts only with opaque
//! [`GpuSurfaceToken`] handles and [`AcceleratedStatus`] — never raw Vulkan
//! handles, file descriptors, or `unsafe` DMA-BUF imports.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::RenderImage;
use gpui_renderer_wgpu::{
    DmabufPlaneImport, ExternalImageLayout, ExternalSurfaceCounters, ExternalSurfaceRegistry,
    GpuSurfaceCapabilities, ImportedGpuTexture, MultiPlaneDmabufImport, SinglePlaneDmabufImport,
    SurfaceImportError, SurfaceReleaseReason,
};

use crate::frame_channel::{SyncWaitError, wait_sync_file};
use crate::frame_protocol::{
    ConsumerCapabilities, ConsumerMessage, DeviceIdentity, DocumentId, FramePublication,
    FrameSequence, GeometryRevision, ImageLayoutContract, MAX_SLOT_COUNT, ModifierCapability,
    PoolAllocation, PoolGeneration, PoolRebuildReason, ProducerMessage, ProducerSync, SessionId,
    SlotIndex, SurfaceKind,
};
use crate::slot_pool::{PresentedFrame, PublishOutcome, RejectReason, SlotPool, SlotPoolStats};

/// Default timeout when awaiting a Linux `sync_file` fence off the UI thread.
pub const SYNC_FILE_WAIT_TIMEOUT: Duration = Duration::from_millis(250);

/// Opaque handle representing a GPU-backed image bound into GPUI's scene.
///
/// The 1x1 `RenderImage` carries only a unique `ImageId` token for GPUI's
/// `Window::paint_image` / `Window::drop_image` lifecycle; its 4-byte dummy
/// buffer is never read or uploaded by `WgpuAtlas`.
#[derive(Clone)]
pub struct GpuSurfaceToken {
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    sequence: FrameSequence,
}

impl GpuSurfaceToken {
    pub fn image(&self) -> Arc<RenderImage> {
        Arc::clone(&self.image)
    }

    pub fn image_id(&self) -> gpui::ImageId {
        self.image.id
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn sequence(&self) -> FrameSequence {
        self.sequence
    }
}

/// Honest runtime status of accelerated presentation. Never masks software
/// pixels as accelerated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcceleratedStatus {
    /// Hardware DMA-BUF import is supported and waiting for or presenting owned
    /// GPU frames from the helper.
    Active {
        device_name: String,
        pool: Option<PoolGeneration>,
        missing_guarantees: Vec<String>,
    },
    /// Safe hardware DMA-BUF import or presentation is blocked; browser shell
    /// remains usable and explicitly states why.
    Unavailable {
        reason: String,
        missing_guarantees: Vec<String>,
    },
}

/// Errors returned when rejecting or importing a pool allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolAcceptError {
    Rejected(RejectReason),
    Layout(String),
    Import(SurfaceImportError),
}

impl std::fmt::Display for PoolAcceptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(r) => write!(f, "pool rejected: {r:?}"),
            Self::Layout(msg) => write!(f, "invalid plane layout: {msg}"),
            Self::Import(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for PoolAcceptError {}

/// Outcome of publishing one frame through [`GpuFrameConsumer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameConsumeOutcome {
    Accepted {
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    },
    Rejected(RejectReason),
    SyncFailed(SyncWaitError),
}

/// Narrow typed consumer interface for Phase 2.3 producer integration.
pub trait GpuFrameConsumer {
    fn capabilities(&self) -> ConsumerCapabilities;
    fn status(&self) -> AcceleratedStatus;
    fn accept_pool(&mut self, allocation: PoolAllocation) -> Result<(), PoolAcceptError>;
    fn publish_frame(&mut self, frame: FramePublication) -> FrameConsumeOutcome;
    fn destroy_pool(&mut self, session: SessionId, pool: PoolGeneration);
    fn drain_outgoing(&mut self) -> Vec<ConsumerMessage>;
}

/// Converts `gpui_renderer_wgpu`'s capability report into the wire-typed
/// [`ConsumerCapabilities`] exchanged with the Phase 2.3 helper producer.
pub fn to_consumer_capabilities(caps: &GpuSurfaceCapabilities) -> ConsumerCapabilities {
    ConsumerCapabilities {
        device_name: caps.device_name.clone(),
        driver_name: caps.driver_name.clone(),
        driver_info: caps.driver_info.clone(),
        backend: caps.backend.clone(),
        is_software_emulated: caps.is_software_emulated,
        max_texture_dimension_2d: caps.max_texture_dimension_2d,
        max_slots: MAX_SLOT_COUNT as u32,
        device_identity: caps.device_identity.map(|id| DeviceIdentity {
            vendor_id: id.vendor_id,
            device_id: id.device_id,
            device_uuid: id.device_uuid,
            driver_uuid: id.driver_uuid,
        }),
        has_external_memory_fd: caps.has_external_memory_fd,
        has_external_memory_dma_buf: caps.has_external_memory_dma_buf,
        has_drm_format_modifier: caps.has_drm_format_modifier,
        has_external_semaphore_fd: caps.has_external_semaphore_fd,
        has_queue_family_foreign: caps.has_queue_family_foreign,
        supported_bgra8_modifiers: caps
            .supported_bgra8_modifiers
            .iter()
            .map(|m| ModifierCapability {
                modifier: m.modifier,
                plane_count: m.plane_count,
                sampled_importable: m.sampled_importable,
                max_width: m.max_width,
                max_height: m.max_height,
            })
            .collect(),
        missing_guarantees: caps.missing_guarantees.clone(),
    }
}

/// Allocates a tiny 1x1 dummy `RenderImage` whose `ImageId` serves solely as an
/// opaque GPUI scene token. Its 4 bytes are never read or uploaded for
/// registered external GPU surfaces.
pub fn allocate_surface_token_image() -> Arc<RenderImage> {
    let pixel = image::RgbaImage::from_raw(1, 1, vec![0, 0, 0, 0]).expect("1x1 dummy token");
    Arc::new(RenderImage::new([image::Frame::new(pixel)]))
}

/// Creates a synthetic GPU checkerboard surface on GPUI's `wgpu::Device`
/// (rendered purely on GPU with zero CPU pixel upload).
pub fn create_synthetic_checkerboard_surface(
    registry: &ExternalSurfaceRegistry,
    width: u32,
    height: u32,
    tile_px: u32,
    color_a_rgba: [f32; 4],
    color_b_rgba: [f32; 4],
) -> Result<GpuSurfaceToken, String> {
    let texture = registry
        .create_synthetic_checkerboard(width, height, tile_px, color_a_rgba, color_b_rgba)
        .map_err(|err| err.to_string())?;
    let image = allocate_surface_token_image();
    registry
        .bind_surface(image.id, texture, None)
        .map_err(|err| err.to_string())?;
    Ok(GpuSurfaceToken {
        image,
        width,
        height,
        sequence: FrameSequence(1),
    })
}

struct CompletedRelease {
    pool: PoolGeneration,
    slot: SlotIndex,
    sequence: FrameSequence,
    reason: SurfaceReleaseReason,
}

/// Concrete Phase 2.4 consumer owning imported single-plane DMA-BUF slots,
/// coordinating with GPUI's `ExternalSurfaceRegistry` and the bounded
/// `SlotPool`.
pub struct OwnedFrameConsumer {
    registry: Arc<ExternalSurfaceRegistry>,
    pool: SlotPool,
    imported_slots: Vec<Option<Arc<ImportedGpuTexture>>>,
    completed_releases: Arc<Mutex<Vec<CompletedRelease>>>,
    release_waker: Option<Arc<dyn Fn() + Send + Sync>>,
    active_token: Option<(PresentedFrame, GpuSurfaceToken)>,
    unavailable_override: Option<(String, Vec<String>)>,
}

impl OwnedFrameConsumer {
    pub fn new(
        registry: Arc<ExternalSurfaceRegistry>,
        session: SessionId,
        surface: SurfaceKind,
        initial_geometry: GeometryRevision,
    ) -> Self {
        let device_gen = registry.device_generation();
        let pool = SlotPool::new(session, surface, initial_geometry, device_gen);
        Self {
            registry,
            pool,
            imported_slots: Vec::new(),
            completed_releases: Arc::new(Mutex::new(Vec::new())),
            release_waker: None,
            active_token: None,
            unavailable_override: None,
        }
    }

    /// Registers a wake callback invoked whenever a GPU submission completes
    /// or device loss occurs, so the host can promptly flush `SlotReleased` /
    /// `RequestPoolRebuild` back to the producer without polling.
    pub fn set_release_waker(&mut self, waker: Arc<dyn Fn() + Send + Sync>) {
        let device_waker = Arc::clone(&waker);
        self.registry.on_device_lost(move |_| device_waker());
        self.release_waker = Some(waker);
    }

    pub fn registry(&self) -> &Arc<ExternalSurfaceRegistry> {
        &self.registry
    }

    pub fn stats(&self) -> SlotPoolStats {
        self.pool.stats()
    }

    pub fn gpu_counters(&self) -> ExternalSurfaceCounters {
        self.registry.counters()
    }

    pub fn active_token(&self) -> Option<&GpuSurfaceToken> {
        self.active_token.as_ref().map(|(_, token)| token)
    }

    pub fn set_document(&mut self, document: DocumentId) -> Option<GpuSurfaceToken> {
        self.drain_gpu_completions();
        let retired = self.pool.set_document(document);
        self.take_retired_token(retired)
    }

    pub fn set_geometry(&mut self, geometry: GeometryRevision) -> Option<GpuSurfaceToken> {
        self.drain_gpu_completions();
        let advanced = geometry > self.pool.active_geometry();
        let retired = self.pool.set_geometry(geometry);
        if advanced {
            // Release all idle old-geometry DMA-BUF imports immediately so the
            // kernel can reclaim their memory before the resized pool allocates.
            // Any displayed retained frame holds its own Arc<ImportedGpuTexture>
            // inside ExternalSurfaceRegistry until dropped by GPUI.
            self.imported_slots.clear();
        }
        self.take_retired_token(retired)
    }

    pub fn set_visible(&mut self, visible: bool) {
        self.drain_gpu_completions();
        self.pool.set_visible(visible);
    }

    /// Synchronizes device loss generation from GPUI's `ExternalSurfaceRegistry`
    /// and tears down stale-device slots if a recovery occurred.
    pub fn sync_device_generation(&mut self) -> Option<GpuSurfaceToken> {
        self.drain_gpu_completions();
        let current_gen = self.registry.device_generation();
        if current_gen > self.pool.device_generation() {
            self.imported_slots.clear();
            let old_token = self.active_token.take().map(|(_, t)| t);
            self.pool.on_device_lost(current_gen);
            return old_token;
        }
        None
    }

    /// Applies any incoming `ProducerMessage` from the private frame channel.
    pub fn handle_producer_message(&mut self, msg: ProducerMessage) -> Result<(), String> {
        self.drain_gpu_completions();
        match msg {
            ProducerMessage::PoolAllocate(alloc) => match self.accept_pool(alloc) {
                Ok(()) => Ok(()),
                Err(PoolAcceptError::Rejected(
                    RejectReason::StaleGeometry
                    | RejectReason::StalePool
                    | RejectReason::WrongSession
                    | RejectReason::WrongSurface,
                )) => {
                    // Benign stale pool allocation (e.g. resize raced in-flight
                    // PoolAllocate); transferred OwnedFds were already closed on drop.
                    Ok(())
                }
                Err(err) => {
                    let reason = err.to_string();
                    let missing = self.capabilities().missing_guarantees;
                    self.unavailable_override = Some((reason.clone(), missing));
                    Err(reason)
                }
            },
            ProducerMessage::FrameReady(frame) => match self.publish_frame(frame) {
                FrameConsumeOutcome::Accepted { .. } => Ok(()),
                FrameConsumeOutcome::Rejected(_) => Ok(()),
                FrameConsumeOutcome::SyncFailed(err) => Err(err.to_string()),
            },
            ProducerMessage::ProducerCongested {
                session,
                document,
                geometry,
                surface,
                pool,
                ..
            } => {
                self.pool
                    .on_producer_congested(session, document, geometry, surface, pool);
                Ok(())
            }
            ProducerMessage::PoolDestroy { session, pool } => {
                self.destroy_pool(session, pool);
                Ok(())
            }
            ProducerMessage::AcceleratedUnavailable {
                session,
                reason,
                missing_guarantees,
            } => {
                if session == self.pool.session() {
                    self.unavailable_override = Some((reason.clone(), missing_guarantees));
                    return Err(reason);
                }
                Ok(())
            }
        }
    }

    /// Acquires the newest validated `Ready` frame and binds it to an opaque
    /// [`GpuSurfaceToken`] for GPUI's `Window::paint_image`.
    ///
    /// Returns `(new_token, previous_token_to_drop)`. The caller MUST pass
    /// `previous_token_to_drop` to `window.drop_image(...)` so GPUI retains it
    /// until no longer needed for redraw and then triggers GPU-completion-gated
    /// slot release.
    pub fn acquire_next_token(&mut self) -> Option<(GpuSurfaceToken, Option<GpuSurfaceToken>)> {
        self.drain_gpu_completions();
        let (presented, retired) = self.pool.acquire_for_present()?;
        let texture = self
            .imported_slots
            .get(presented.slot.0 as usize)
            .and_then(|slot| slot.as_ref())
            .cloned()?;

        let image = allocate_surface_token_image();
        let completed_releases = Arc::clone(&self.completed_releases);
        let waker = self.release_waker.clone();
        let pool_gen = presented.pool;
        let slot_idx = presented.slot;
        let sequence = presented.sequence;
        let on_released = Box::new(move |reason: SurfaceReleaseReason| {
            if let Ok(mut queue) = completed_releases.lock() {
                queue.push(CompletedRelease {
                    pool: pool_gen,
                    slot: slot_idx,
                    sequence,
                    reason,
                });
            }
            if let Some(wake) = &waker {
                wake();
            }
        });

        if self
            .registry
            .bind_surface(image.id, Arc::clone(&texture), Some(on_released))
            .is_err()
        {
            self.pool
                .mark_binding_released(pool_gen, slot_idx, sequence);
            return None;
        }

        let token = GpuSurfaceToken {
            image,
            width: texture.width(),
            height: texture.height(),
            sequence,
        };
        let previous = self.take_retired_token(retired);
        self.active_token = Some((presented, token.clone()));
        Some((token, previous))
    }

    /// Explicitly releases a token when not running inside a GPUI `Window`
    /// (for offscreen/unit tests). Production GPUI windows use `window.drop_image`.
    pub fn release_token_direct(&mut self, token: &GpuSurfaceToken) {
        self.registry.release_surface(token.image_id());
        self.drain_gpu_completions();
    }

    /// Polls GPU work completion callbacks queued from `WgpuRendererCore` and
    /// feeds them into the bounded `SlotPool`.
    pub fn drain_gpu_completions(&mut self) {
        let completed: Vec<CompletedRelease> = {
            let mut guard = self.completed_releases.lock().unwrap();
            std::mem::take(&mut *guard)
        };
        for item in completed {
            match item.reason {
                SurfaceReleaseReason::GpuCompleted | SurfaceReleaseReason::Destroyed => {
                    self.pool
                        .mark_binding_released(item.pool, item.slot, item.sequence);
                }
                SurfaceReleaseReason::DeviceLost => {
                    let _ = self.sync_device_generation();
                }
            }
        }
    }

    fn take_retired_token(&mut self, retired: Option<PresentedFrame>) -> Option<GpuSurfaceToken> {
        let retired = retired?;
        if self
            .active_token
            .as_ref()
            .is_some_and(|(active, _)| *active == retired)
        {
            return self.active_token.take().map(|(_, token)| token);
        }
        None
    }
}

impl GpuFrameConsumer for OwnedFrameConsumer {
    fn capabilities(&self) -> ConsumerCapabilities {
        to_consumer_capabilities(&self.registry.capabilities())
    }

    fn status(&self) -> AcceleratedStatus {
        if let Some((reason, missing_guarantees)) = &self.unavailable_override {
            return AcceleratedStatus::Unavailable {
                reason: reason.clone(),
                missing_guarantees: missing_guarantees.clone(),
            };
        }
        let caps = self.capabilities();
        if let Some(reason) = caps.unavailable_reason() {
            AcceleratedStatus::Unavailable {
                reason,
                missing_guarantees: caps.missing_guarantees,
            }
        } else {
            AcceleratedStatus::Active {
                device_name: caps.device_name,
                pool: self.pool.active_pool(),
                missing_guarantees: caps.missing_guarantees,
            }
        }
    }

    fn accept_pool(&mut self, allocation: PoolAllocation) -> Result<(), PoolAcceptError> {
        self.drain_gpu_completions();
        let slot_count = allocation.slots.len();
        if slot_count == 0 || slot_count > MAX_SLOT_COUNT {
            return Err(PoolAcceptError::Rejected(RejectReason::InvalidSlotCount));
        }

        // Validate contiguous 0..slot_count indices and plane layouts before
        // importing any Vulkan resource.
        let max_dim = self.registry.capabilities().max_texture_dimension_2d;
        let mut seen = vec![false; slot_count];
        for desc in &allocation.slots {
            let idx = desc.slot.0 as usize;
            if idx >= slot_count {
                return Err(PoolAcceptError::Rejected(RejectReason::InvalidSlotIndex));
            }
            if seen[idx] {
                return Err(PoolAcceptError::Rejected(RejectReason::DuplicateSlotIndex));
            }
            seen[idx] = true;
            desc.validate(max_dim)
                .map_err(|err| PoolAcceptError::Layout(err.to_string()))?;
        }

        // Validate session/surface/geometry/pool generation first; if rejected,
        // `allocation` drops here and closes every transferred `OwnedFd`.
        self.pool
            .install_pool(
                allocation.session,
                allocation.geometry,
                allocation.surface,
                allocation.pool,
                slot_count,
            )
            .map_err(PoolAcceptError::Rejected)?;

        // Drop previous pool imports before importing the replacement pool so
        // rebuilds never hold 2× imported DMA-BUFs simultaneously.
        self.imported_slots.clear();

        let expected_uuid = allocation.device.map(|d| d.device_uuid);
        let mut imported: Vec<Option<Arc<ImportedGpuTexture>>> = vec![None; slot_count];
        for desc in allocation.slots {
            let layout = match desc.plane.layout {
                ImageLayoutContract::General => ExternalImageLayout::General,
                ImageLayoutContract::ShaderReadOnlyOptimal => {
                    ExternalImageLayout::ShaderReadOnlyOptimal
                }
            };
            let tex = if desc.extra_planes.is_empty() {
                self.registry
                    .import_single_plane_dmabuf(SinglePlaneDmabufImport {
                        fd: desc.fd,
                        width: desc.plane.width,
                        height: desc.plane.height,
                        drm_modifier: desc.plane.drm_modifier,
                        stride: desc.plane.stride,
                        offset: desc.plane.offset,
                        size_bytes: desc.plane.size_bytes,
                        layout,
                        expected_device_uuid: expected_uuid,
                    })
            } else {
                let mut planes = Vec::with_capacity(1 + desc.extra_planes.len());
                planes.push(DmabufPlaneImport {
                    fd: desc.fd,
                    stride: desc.plane.stride,
                    offset: desc.plane.offset,
                    size_bytes: desc.plane.size_bytes,
                });
                for extra in desc.extra_planes {
                    planes.push(DmabufPlaneImport {
                        fd: extra.fd,
                        stride: extra.layout.stride,
                        offset: extra.layout.offset,
                        size_bytes: extra.layout.size_bytes,
                    });
                }
                self.registry
                    .import_multi_plane_dmabuf(MultiPlaneDmabufImport {
                        planes,
                        width: desc.plane.width,
                        height: desc.plane.height,
                        drm_modifier: desc.plane.drm_modifier,
                        layout,
                        expected_device_uuid: expected_uuid,
                        acquire_fence: None,
                    })
            }
            .map_err(|err| {
                // Tear down the half-installed pool and request rebuild.
                self.pool.destroy_pool(allocation.session, allocation.pool);
                PoolAcceptError::Import(err)
            })?;
            imported[desc.slot.0 as usize] = Some(tex);
        }

        self.imported_slots = imported;
        self.unavailable_override = None;
        Ok(())
    }

    fn publish_frame(&mut self, frame: FramePublication) -> FrameConsumeOutcome {
        self.drain_gpu_completions();
        // If the producer attached a Linux `sync_file` fence, wait for it
        // within a bounded timeout (Vulkan `VK_KHR_external_semaphore_fd` is
        // not enabled by pinned wgpu-hal 31.0.1).
        if let ProducerSync::SyncFile(sync_fd) = frame.sync
            && let Err(err) = wait_sync_file(sync_fd, SYNC_FILE_WAIT_TIMEOUT)
        {
            return FrameConsumeOutcome::SyncFailed(err);
        }

        match self.pool.publish_frame(
            frame.session,
            frame.document,
            frame.geometry,
            frame.surface,
            frame.pool,
            frame.slot,
            frame.sequence,
        ) {
            PublishOutcome::Accepted {
                pool,
                slot,
                sequence,
                ..
            } => FrameConsumeOutcome::Accepted {
                pool,
                slot,
                sequence,
            },
            PublishOutcome::Rejected(reason) => FrameConsumeOutcome::Rejected(reason),
        }
    }

    fn destroy_pool(&mut self, session: SessionId, pool: PoolGeneration) {
        self.drain_gpu_completions();
        if self.pool.active_pool() == Some(pool) {
            self.imported_slots.clear();
        }
        self.pool.destroy_pool(session, pool);
    }

    fn drain_outgoing(&mut self) -> Vec<ConsumerMessage> {
        self.drain_gpu_completions();
        self.pool.drain_outgoing()
    }
}

/// Requests a pool rebuild message for a failed import.
pub fn pool_rebuild_message(
    session: SessionId,
    geometry: GeometryRevision,
    surface: SurfaceKind,
    reason: PoolRebuildReason,
) -> ConsumerMessage {
    ConsumerMessage::RequestPoolRebuild {
        session,
        geometry,
        surface,
        reason,
    }
}
