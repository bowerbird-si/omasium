//! External GPU surface registry and single-plane DMA-BUF / synthetic GPU
//! texture support for GPUI's wgpu renderer.
//!
//! All Vulkan handles, DMA-BUF file descriptors, and `unsafe` HAL imports stay
//! inside this module so application views only interact with opaque handles.

use std::collections::HashMap;
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result};
use gpui::{
    AtlasTextureId, AtlasTextureKind, AtlasTile, Bounds, DevicePixels, ImageId, Point, Scene, Size,
    TileId,
};
use parking_lot::Mutex;

use crate::{WgpuAtlas, WgpuContext, WgpuTextureInfo};

/// Reserved high bit in `AtlasTextureId::index` distinguishing external GPU
/// surfaces from CPU-uploaded atlas pages.
const EXTERNAL_TEXTURE_FLAG: u32 = 1 << 31;

/// Invalid DRM format modifier (`DRM_FORMAT_MOD_INVALID`).
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Linear DRM format modifier (`DRM_FORMAT_MOD_LINEAR`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Maximum number of DRM DMA-BUF memory planes supported per surface (Intel CCS,
/// AMD DCC, and multi-plane tiled modifiers).
pub const MAX_DMABUF_PLANES: usize = 4;

/// Returns true if `id` refers to an external GPU surface rather than a packed
/// CPU atlas texture.
#[inline]
pub(crate) fn is_external_texture_id(id: AtlasTextureId) -> bool {
    id.kind == AtlasTextureKind::Polychrome && (id.index & EXTERNAL_TEXTURE_FLAG) != 0
}

#[inline]
fn external_texture_id(slot_id: u32) -> AtlasTextureId {
    AtlasTextureId {
        index: EXTERNAL_TEXTURE_FLAG | (slot_id & !EXTERNAL_TEXTURE_FLAG),
        kind: AtlasTextureKind::Polychrome,
    }
}

/// Reason an external GPU surface binding was released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceReleaseReason {
    /// GPUI stopped referencing the binding and every GPU submission that
    /// sampled it has completed.
    GpuCompleted,
    /// The renderer's GPU device was lost and recreated.
    DeviceLost,
    /// The registry or binding was torn down explicitly.
    Destroyed,
}

/// Expected Vulkan image layout of an imported external DMA-BUF between frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalImageLayout {
    /// Image stays in `VK_IMAGE_LAYOUT_GENERAL` outside the GPUI render pass.
    /// The renderer transitions `GENERAL -> SHADER_READ_ONLY_OPTIMAL` before
    /// sampling and `SHADER_READ_ONLY_OPTIMAL -> GENERAL` after the render pass.
    General,
    /// Image is already in `VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL`; the
    /// renderer emits a read-cache invalidation barrier before sampling.
    ShaderReadOnlyOptimal,
}

/// Vulkan physical device identity used to reject cross-GPU DMA-BUF imports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VulkanDeviceIdentity {
    pub vendor_id: u32,
    pub device_id: u32,
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}

/// Single-plane `VK_FORMAT_B8G8R8A8_UNORM` DRM format modifier capability on
/// GPUI's actual wgpu device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmModifierCapability {
    pub modifier: u64,
    pub plane_count: u32,
    pub sampled_importable: bool,
    pub max_width: u32,
    pub max_height: u32,
}

/// Honest GPU surface capability report queried from GPUI's actual renderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuSurfaceCapabilities {
    pub device_name: String,
    pub driver_name: String,
    pub driver_info: String,
    pub backend: String,
    pub is_software_emulated: bool,
    pub max_texture_dimension_2d: u32,
    pub device_identity: Option<VulkanDeviceIdentity>,
    pub has_external_memory_fd: bool,
    pub has_external_memory_dma_buf: bool,
    pub has_drm_format_modifier: bool,
    pub has_external_semaphore_fd: bool,
    pub has_queue_family_foreign: bool,
    pub supported_bgra8_modifiers: Vec<DrmModifierCapability>,
    pub missing_guarantees: Vec<String>,
}

impl GpuSurfaceCapabilities {
    /// Returns true if single- or multi-plane (`1..=4`) BGRA8888 DMA-BUF import
    /// is supported on a non-software GPU device.
    pub fn supports_dmabuf_import(&self) -> bool {
        !self.is_software_emulated
            && self.has_external_memory_fd
            && self.has_external_memory_dma_buf
            && self.has_drm_format_modifier
            && self.supported_bgra8_modifiers.iter().any(|m| {
                (1..=MAX_DMABUF_PLANES as u32).contains(&m.plane_count) && m.sampled_importable
            })
    }

    pub fn supports_modifier(&self, modifier: u64) -> Option<DrmModifierCapability> {
        self.supported_bgra8_modifiers.iter().copied().find(|m| {
            m.modifier == modifier
                && (1..=MAX_DMABUF_PLANES as u32).contains(&m.plane_count)
                && m.sampled_importable
        })
    }
}

/// One memory plane of a multi-plane BGRA8888 DMA-BUF import.
#[cfg(unix)]
#[derive(Debug)]
pub struct DmabufPlaneImport {
    pub fd: OwnedFd,
    pub stride: u64,
    pub offset: u64,
    pub size_bytes: u64,
}

/// Descriptor for importing a single- or multi-plane (`1..=4`) BGRA8888 DMA-BUF
/// (including Intel CCS / AMD DCC auxiliary planes) onto GPUI's Vulkan device,
/// with an optional Linux `sync_file` acquire fence.
#[cfg(unix)]
#[derive(Debug)]
pub struct MultiPlaneDmabufImport {
    pub planes: Vec<DmabufPlaneImport>,
    pub width: u32,
    pub height: u32,
    pub drm_modifier: u64,
    pub layout: ExternalImageLayout,
    pub expected_device_uuid: Option<[u8; 16]>,
    pub acquire_fence: Option<OwnedFd>,
}

/// Descriptor for importing one Omasium-owned single-plane BGRA8888 DMA-BUF
/// onto GPUI's existing Vulkan/wgpu device.
#[cfg(unix)]
#[derive(Debug)]
pub struct SinglePlaneDmabufImport {
    pub fd: OwnedFd,
    pub width: u32,
    pub height: u32,
    pub drm_modifier: u64,
    pub stride: u64,
    pub offset: u64,
    pub size_bytes: u64,
    pub layout: ExternalImageLayout,
    pub expected_device_uuid: Option<[u8; 16]>,
}

/// Explicit failure reasons for external GPU texture import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceImportError {
    SoftwareAdapterUnsupported(String),
    NonVulkanBackend(String),
    MissingExtension(&'static str),
    DeviceMismatch {
        expected: [u8; 16],
        actual: [u8; 16],
    },
    InvalidModifier(u64),
    UnsupportedModifier(u64),
    InvalidDimensions {
        width: u32,
        height: u32,
        max_dimension: u32,
    },
    InvalidPlaneLayout(String),
    UnsupportedPlaneCount {
        expected: u32,
        actual: usize,
    },
    AcquireFenceFailed(String),
    VulkanImportFailed(String),
}

impl std::fmt::Display for SurfaceImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SoftwareAdapterUnsupported(name) => {
                write!(f, "software adapter ({name}) cannot import hardware DMA-BUF")
            }
            Self::NonVulkanBackend(backend) => {
                write!(f, "backend {backend} does not support Linux DMA-BUF import")
            }
            Self::MissingExtension(ext) => write!(f, "missing Vulkan extension {ext}"),
            Self::DeviceMismatch { .. } => {
                write!(f, "producer GPU device UUID does not match GPUI device")
            }
            Self::InvalidModifier(modifier) => {
                write!(f, "rejected invalid/unknown DRM modifier {modifier:#x}")
            }
            Self::UnsupportedModifier(modifier) => {
                write!(
                    f,
                    "single-plane BGRA8888 DMA-BUF import unsupported for modifier {modifier:#x}"
                )
            }
            Self::InvalidDimensions {
                width,
                height,
                max_dimension,
            } => write!(
                f,
                "invalid surface dimensions {width}x{height} (max {max_dimension})"
            ),
            Self::InvalidPlaneLayout(msg) => write!(f, "invalid plane layout: {msg}"),
            Self::UnsupportedPlaneCount { expected, actual } => write!(
                f,
                "DRM modifier expects {expected} plane(s), received {actual}"
            ),
            Self::AcquireFenceFailed(msg) => {
                write!(f, "sync_file acquire fence wait failed: {msg}")
            }
            Self::VulkanImportFailed(msg) => write!(f, "Vulkan DMA-BUF import failed: {msg}"),
        }
    }
}

impl std::error::Error for SurfaceImportError {}

/// An owned GPU texture allocated or imported on GPUI's wgpu device.
///
/// Kept alive by `Arc` across all in-flight GPU command submissions so Vulkan
/// memory is never destroyed while still referenced by the GPU.
pub struct ImportedGpuTexture {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    width: u32,
    height: u32,
    device_generation: u64,
    external_layout: Option<ExternalImageLayout>,
}

impl ImportedGpuTexture {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn device_generation(&self) -> u64 {
        self.device_generation
    }

    pub fn external_layout(&self) -> Option<ExternalImageLayout> {
        self.external_layout
    }
}

/// Diagnostic counters proving zero CPU uploads and tracking GPU completions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExternalSurfaceCounters {
    pub cpu_upload_bytes: u64,
    pub frames_submitted: u64,
    pub gpu_completions: u64,
    pub active_bindings: usize,
    pub device_generation: u64,
}

type ReleaseCallback = Box<dyn FnOnce(SurfaceReleaseReason) + Send>;
type DeviceLostCallback = Box<dyn Fn(u64) + Send + Sync>;

struct BindingEntry {
    texture_id: AtlasTextureId,
    texture_generation: u64,
    texture: Arc<ImportedGpuTexture>,
    gpui_retained: bool,
    in_flight_gpu: u32,
    on_released: Option<ReleaseCallback>,
}

struct RegistryState {
    adapter: Option<wgpu::Adapter>,
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    device_generation: u64,
    next_slot_id: u32,
    next_texture_generation: u64,
    bindings_by_image: HashMap<ImageId, BindingEntry>,
    image_by_texture: HashMap<AtlasTextureId, ImageId>,
    device_lost_listeners: Vec<DeviceLostCallback>,
    cached_capabilities: Option<(u64, GpuSurfaceCapabilities)>,
}

/// Stable, `Send + Sync` identifier derived from a native window handle so each
/// GPUI window resolves its own `WgpuAtlas` / `ExternalSurfaceRegistry` instead
/// of competing over a single process-global slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WindowSurfaceKey {
    Wayland(usize),
    Xcb(u32),
    Xlib(u64),
    Win32(isize),
    AppKit(usize),
    Other(u64),
}

impl WindowSurfaceKey {
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn from_raw(raw: raw_window_handle::RawWindowHandle) -> Option<Self> {
        use raw_window_handle::RawWindowHandle;
        match raw {
            RawWindowHandle::Wayland(h) => Some(Self::Wayland(h.surface.as_ptr() as usize)),
            RawWindowHandle::Xcb(h) => Some(Self::Xcb(h.window.get())),
            RawWindowHandle::Xlib(h) => Some(Self::Xlib(h.window as u64)),
            RawWindowHandle::Win32(h) => Some(Self::Win32(h.hwnd.get())),
            RawWindowHandle::AppKit(h) => Some(Self::AppKit(h.ns_view.as_ptr() as usize)),
            _ => {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                raw.hash(&mut hasher);
                Some(Self::Other(hasher.finish()))
            }
        }
    }
}

/// Process-local fallback active surface registry (kept for single-window tests
/// and callers without a `HasWindowHandle`).
static ACTIVE_REGISTRY: Mutex<Option<Arc<ExternalSurfaceRegistry>>> = Mutex::new(None);

/// Per-window external surface registry table keyed by native window handle.
/// Stores `Weak` references so closed windows never leak and GPU device recovery
/// (which preserves `WgpuAtlas`) keeps the same entry alive without drop races.
static WINDOW_REGISTRIES: Mutex<
    Option<HashMap<WindowSurfaceKey, std::sync::Weak<ExternalSurfaceRegistry>>>,
> = Mutex::new(None);

pub(crate) fn register_active_surface_registry(registry: Arc<ExternalSurfaceRegistry>) {
    *ACTIVE_REGISTRY.lock() = Some(registry);
}

pub(crate) fn register_window_surface_registry(
    key: WindowSurfaceKey,
    registry: &Arc<ExternalSurfaceRegistry>,
) {
    let mut map_guard = WINDOW_REGISTRIES.lock();
    let map = map_guard.get_or_insert_with(HashMap::new);
    map.retain(|_, weak| weak.strong_count() > 0);
    map.insert(key, Arc::downgrade(registry));
}

/// Returns the external surface registry attached to the specific GPUI window's
/// `WgpuAtlas`, preventing multi-window applications (e.g., main browser + Peek
/// + PiP) from binding textures to another window's atlas.
#[cfg(not(target_family = "wasm"))]
pub fn surface_registry_for_window<W: raw_window_handle::HasWindowHandle>(
    window: &W,
) -> Option<Arc<ExternalSurfaceRegistry>> {
    let raw = window.window_handle().ok()?.as_raw();
    let key = WindowSurfaceKey::from_raw(raw)?;
    let map_guard = WINDOW_REGISTRIES.lock();
    map_guard
        .as_ref()
        .and_then(|map| map.get(&key))
        .and_then(std::sync::Weak::upgrade)
}

/// Returns the most recently created GPUI window renderer's external surface
/// registry, if a `WgpuRenderer` has been created. Prefer
/// [`surface_registry_for_window`] in multi-window applications.
pub fn active_surface_registry() -> Option<Arc<ExternalSurfaceRegistry>> {
    ACTIVE_REGISTRY.lock().clone()
}

/// Thread-safe registry attached to a `WgpuAtlas` / `WgpuRendererCore`.
pub struct ExternalSurfaceRegistry {
    state: Mutex<RegistryState>,
    cpu_upload_bytes: AtomicU64,
    frames_submitted: AtomicU64,
    gpu_completions: AtomicU64,
}

impl ExternalSurfaceRegistry {
    pub(crate) fn new(
        adapter: Option<wgpu::Adapter>,
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
    ) -> Self {
        Self {
            state: Mutex::new(RegistryState {
                adapter,
                device,
                queue,
                device_generation: 1,
                next_slot_id: 1,
                next_texture_generation: 1,
                bindings_by_image: HashMap::new(),
                image_by_texture: HashMap::new(),
                device_lost_listeners: Vec::new(),
                cached_capabilities: None,
            }),
            cpu_upload_bytes: AtomicU64::new(0),
            frames_submitted: AtomicU64::new(0),
            gpu_completions: AtomicU64::new(0),
        }
    }

    pub fn device_generation(&self) -> u64 {
        self.state.lock().device_generation
    }

    pub fn counters(&self) -> ExternalSurfaceCounters {
        let state = self.state.lock();
        ExternalSurfaceCounters {
            cpu_upload_bytes: self.cpu_upload_bytes.load(Ordering::Relaxed),
            frames_submitted: self.frames_submitted.load(Ordering::Relaxed),
            gpu_completions: self.gpu_completions.load(Ordering::Relaxed),
            active_bindings: state.bindings_by_image.len(),
            device_generation: state.device_generation,
        }
    }

    /// Registers a listener invoked whenever GPUI recovers from device loss
    /// and switches to a new `wgpu::Device`.
    pub fn on_device_lost(&self, listener: impl Fn(u64) + Send + Sync + 'static) {
        self.state
            .lock()
            .device_lost_listeners
            .push(Box::new(listener));
    }

    /// Queries real Vulkan / wgpu DMA-BUF import capabilities on GPUI's device,
    /// cached per `device_generation` so 120 Hz rendering never re-probes the driver.
    pub fn capabilities(&self) -> GpuSurfaceCapabilities {
        let (adapter, device, device_gen) = {
            let state = self.state.lock();
            if let Some((cached_gen, cached)) = &state.cached_capabilities
                && *cached_gen == state.device_generation
            {
                return cached.clone();
            }
            (
                state.adapter.clone(),
                Arc::clone(&state.device),
                state.device_generation,
            )
        };
        let caps = query_capabilities(adapter.as_ref(), &device);
        let mut state = self.state.lock();
        if state.device_generation == device_gen {
            state.cached_capabilities = Some((device_gen, caps.clone()));
        }
        caps
    }

    /// Allocates a synthetic checkerboard texture rendered purely on GPUI's GPU
    /// via a fullscreen WGSL render pass (zero CPU pixel buffer, zero upload).
    pub fn create_synthetic_checkerboard(
        &self,
        width: u32,
        height: u32,
        tile_px: u32,
        color_a_rgba: [f32; 4],
        color_b_rgba: [f32; 4],
    ) -> Result<Arc<ImportedGpuTexture>> {
        let (device, queue, device_generation) = {
            let state = self.state.lock();
            (
                Arc::clone(&state.device),
                Arc::clone(&state.queue),
                state.device_generation,
            )
        };
        let max_dim = device.limits().max_texture_dimension_2d;
        anyhow::ensure!(
            width > 0 && height > 0 && width <= max_dim && height <= max_dim,
            "invalid synthetic checkerboard size {width}x{height} (max {max_dim})"
        );
        let tile_px = tile_px.max(1);

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("omasium_synthetic_checkerboard"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        render_checkerboard_on_gpu(
            &device,
            &queue,
            &view,
            tile_px,
            color_a_rgba,
            color_b_rgba,
        );

        Ok(Arc::new(ImportedGpuTexture {
            texture,
            view,
            width,
            height,
            device_generation,
            external_layout: None,
        }))
    }

    /// Imports an Omasium-owned single-plane BGRA8888 DMA-BUF onto GPUI's
    /// existing Vulkan/wgpu device. Always closes `import.fd` on validation
    /// or import failure.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn import_single_plane_dmabuf(
        &self,
        import: SinglePlaneDmabufImport,
    ) -> std::result::Result<Arc<ImportedGpuTexture>, SurfaceImportError> {
        self.import_multi_plane_dmabuf(MultiPlaneDmabufImport {
            planes: vec![DmabufPlaneImport {
                fd: import.fd,
                stride: import.stride,
                offset: import.offset,
                size_bytes: import.size_bytes,
            }],
            width: import.width,
            height: import.height,
            drm_modifier: import.drm_modifier,
            layout: import.layout,
            expected_device_uuid: import.expected_device_uuid,
            acquire_fence: None,
        })
    }

    /// Imports an Omasium-owned single- or multi-plane (`1..=4`) BGRA8888 DMA-BUF
    /// (including Intel CCS / AMD DCC auxiliary planes) onto GPUI's existing
    /// Vulkan/wgpu device. Always closes every fd on validation or import failure.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn import_multi_plane_dmabuf(
        &self,
        import: MultiPlaneDmabufImport,
    ) -> std::result::Result<Arc<ImportedGpuTexture>, SurfaceImportError> {
        let (adapter, device, device_generation) = {
            let state = self.state.lock();
            (
                state.adapter.clone(),
                Arc::clone(&state.device),
                state.device_generation,
            )
        };
        import_multi_plane_dmabuf_on_device(adapter.as_ref(), &device, device_generation, import)
    }

    /// Binds an opaque `ImageId` token (allocated by a 1x1 `RenderImage`) to an
    /// owned GPU texture. `on_released` fires only after BOTH GPUI removes the
    /// token from its scene cache AND every GPU submission sampling it finishes.
    pub fn bind_surface(
        &self,
        image_id: ImageId,
        texture: Arc<ImportedGpuTexture>,
        on_released: Option<ReleaseCallback>,
    ) -> Result<()> {
        let mut state = self.state.lock();
        anyhow::ensure!(
            texture.device_generation == state.device_generation,
            "cannot bind GPU texture from retired device generation {} on active generation {}",
            texture.device_generation,
            state.device_generation
        );
        if let Some(old) = state.bindings_by_image.remove(&image_id) {
            state.image_by_texture.remove(&old.texture_id);
            if let Some(cb) = old.on_released {
                drop(state);
                cb(SurfaceReleaseReason::Destroyed);
                state = self.state.lock();
            }
        }
        let slot_id = state.next_slot_id;
        state.next_slot_id = state.next_slot_id.wrapping_add(1).max(1);
        let texture_generation = state.next_texture_generation;
        state.next_texture_generation = state.next_texture_generation.wrapping_add(1).max(1);
        let texture_id = external_texture_id(slot_id);

        state.image_by_texture.insert(texture_id, image_id);
        state.bindings_by_image.insert(
            image_id,
            BindingEntry {
                texture_id,
                texture_generation,
                texture,
                gpui_retained: true,
                in_flight_gpu: 0,
                on_released,
            },
        );
        Ok(())
    }

    /// Explicitly marks an external surface binding as no longer retained by
    /// the caller (used when tearing down without a GPUI `Window::drop_image`).
    pub fn release_surface(&self, image_id: ImageId) -> bool {
        let callback = {
            let mut state = self.state.lock();
            let Some(entry) = state.bindings_by_image.get_mut(&image_id) else {
                return false;
            };
            entry.gpui_retained = false;
            if entry.in_flight_gpu == 0 {
                let removed = state.bindings_by_image.remove(&image_id).unwrap();
                state.image_by_texture.remove(&removed.texture_id);
                removed.on_released
            } else {
                None
            }
        };
        if let Some(cb) = callback {
            cb(SurfaceReleaseReason::GpuCompleted);
        }
        true
    }

    /// Polls the underlying wgpu device so completed `on_submitted_work_done`
    /// callbacks run promptly.
    pub fn poll_device(&self, wait: bool) {
        let device = Arc::clone(&self.state.lock().device);
        let poll_type = if wait {
            wgpu::PollType::wait_indefinitely()
        } else {
            wgpu::PollType::Poll
        };
        let _ = device.poll(poll_type);
    }

    pub(crate) fn lookup_tile(&self, image_id: ImageId) -> Option<AtlasTile> {
        let state = self.state.lock();
        let entry = state.bindings_by_image.get(&image_id)?;
        Some(AtlasTile {
            texture_id: entry.texture_id,
            tile_id: TileId(0),
            padding: 0,
            bounds: Bounds {
                origin: Point {
                    x: DevicePixels(0),
                    y: DevicePixels(0),
                },
                size: Size {
                    width: DevicePixels(entry.texture.width as i32),
                    height: DevicePixels(entry.texture.height as i32),
                },
            },
        })
    }

    pub(crate) fn get_texture_info(&self, id: AtlasTextureId) -> Option<WgpuTextureInfo> {
        let state = self.state.lock();
        let image_id = state.image_by_texture.get(&id)?;
        let entry = state.bindings_by_image.get(image_id)?;
        Some(WgpuTextureInfo {
            view: entry.texture.view.clone(),
            generation: entry.texture_generation,
        })
    }

    /// Called from `WgpuAtlas::remove` once GPUI's `WindowImageAtlasCache`
    /// confirms the image is no longer in `rendered_frame` or `next_frame`.
    /// Returns `(was_external, needs_reclaim_poll)`.
    pub(crate) fn mark_gpui_removed(&self, image_id: ImageId) -> (bool, bool) {
        let (was_external, needs_poll, callback) = {
            let mut state = self.state.lock();
            let Some(entry) = state.bindings_by_image.get_mut(&image_id) else {
                return (false, false);
            };
            entry.gpui_retained = false;
            if entry.in_flight_gpu == 0 {
                let removed = state.bindings_by_image.remove(&image_id).unwrap();
                state.image_by_texture.remove(&removed.texture_id);
                (true, false, removed.on_released)
            } else {
                (true, true, None)
            }
        };
        if let Some(cb) = callback {
            cb(SurfaceReleaseReason::GpuCompleted);
        }
        (was_external, needs_poll)
    }

    /// Drops all imported GPU surface bindings prior to device-loss recovery so
    /// old DMA-BUF allocations are freed before creating the replacement device.
    pub(crate) fn release_all_for_recovery(&self) {
        let callbacks: Vec<ReleaseCallback> = {
            let mut state = self.state.lock();
            state.image_by_texture.clear();
            state
                .bindings_by_image
                .drain()
                .filter_map(|(_, entry)| entry.on_released)
                .collect()
        };
        for cb in callbacks {
            cb(SurfaceReleaseReason::DeviceLost);
        }
    }

    pub(crate) fn handle_device_lost(&self, context: &WgpuContext) {
        let (new_generation, callbacks, listeners_notify) = {
            let mut state = self.state.lock();
            state.adapter = Some(context.adapter.clone());
            state.device = Arc::clone(&context.device);
            state.queue = Arc::clone(&context.queue);
            state.device_generation = state.device_generation.wrapping_add(1);
            state.cached_capabilities = None;
            let new_generation = state.device_generation;
            let callbacks: Vec<ReleaseCallback> = state
                .bindings_by_image
                .drain()
                .filter_map(|(_, entry)| entry.on_released)
                .collect();
            state.image_by_texture.clear();
            (new_generation, callbacks, !state.device_lost_listeners.is_empty())
        };
        for cb in callbacks {
            cb(SurfaceReleaseReason::DeviceLost);
        }
        if listeners_notify {
            let state = self.state.lock();
            for listener in &state.device_lost_listeners {
                listener(new_generation);
            }
        }
    }

    /// Simulates a device loss generation bump in tests without needing a real
    /// Vulkan `VK_ERROR_DEVICE_LOST`.
    pub fn simulate_device_lost_for_test(&self) -> u64 {
        let (new_generation, callbacks) = {
            let mut state = self.state.lock();
            state.device_generation = state.device_generation.wrapping_add(1);
            state.cached_capabilities = None;
            let new_generation = state.device_generation;
            let callbacks: Vec<ReleaseCallback> = state
                .bindings_by_image
                .drain()
                .filter_map(|(_, entry)| entry.on_released)
                .collect();
            state.image_by_texture.clear();
            (new_generation, callbacks)
        };
        for cb in callbacks {
            cb(SurfaceReleaseReason::DeviceLost);
        }
        let state = self.state.lock();
        for listener in &state.device_lost_listeners {
            listener(new_generation);
        }
        new_generation
    }

    /// Captures all external GPU surfaces referenced by `scene` before encoding
    /// the frame, incrementing `in_flight_gpu` and retaining `Arc<ImportedGpuTexture>`
    /// until the GPU finishes executing this submission.
    pub(crate) fn begin_frame(self: &Arc<Self>, scene: &Scene) -> FrameExternalGuard {
        let mut texture_ids = Vec::new();
        for batch in scene.batches() {
            if let gpui::PrimitiveBatch::PolychromeSprites { texture_id, .. } = batch
                && is_external_texture_id(texture_id)
                && !texture_ids.contains(&texture_id)
            {
                texture_ids.push(texture_id);
            }
        }
        if texture_ids.is_empty() {
            return FrameExternalGuard {
                registry: Arc::clone(self),
                entries: Vec::new(),
            };
        }

        let mut entries = Vec::with_capacity(texture_ids.len());
        let mut state = self.state.lock();
        for texture_id in texture_ids {
            let Some(&image_id) = state.image_by_texture.get(&texture_id) else {
                continue;
            };
            let Some(entry) = state.bindings_by_image.get_mut(&image_id) else {
                continue;
            };
            entry.in_flight_gpu = entry.in_flight_gpu.saturating_add(1);
            entries.push((image_id, Arc::clone(&entry.texture)));
        }
        FrameExternalGuard {
            registry: Arc::clone(self),
            entries,
        }
    }

    fn complete_frame(&self, entries: Vec<(ImageId, Arc<ImportedGpuTexture>)>) {
        self.gpu_completions.fetch_add(1, Ordering::Relaxed);
        let mut callbacks = Vec::new();
        {
            let mut state = self.state.lock();
            for (image_id, _texture_keepalive) in entries {
                if let Some(entry) = state.bindings_by_image.get_mut(&image_id) {
                    entry.in_flight_gpu = entry.in_flight_gpu.saturating_sub(1);
                    if entry.in_flight_gpu == 0 && !entry.gpui_retained {
                        let removed = state.bindings_by_image.remove(&image_id).unwrap();
                        state.image_by_texture.remove(&removed.texture_id);
                        if let Some(cb) = removed.on_released {
                            callbacks.push(cb);
                        }
                    }
                }
            }
        }
        for cb in callbacks {
            cb(SurfaceReleaseReason::GpuCompleted);
        }
    }
}

/// Keeps external GPU textures alive and tracks in-flight GPU completion for
/// one submitted GPUI render frame.
pub(crate) struct FrameExternalGuard {
    registry: Arc<ExternalSurfaceRegistry>,
    entries: Vec<(ImageId, Arc<ImportedGpuTexture>)>,
}

impl FrameExternalGuard {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub(crate) fn encode_acquire_barriers(
        &self,
        device: &wgpu::Device,
    ) -> Option<wgpu::CommandBuffer> {
        let external: Vec<&ImportedGpuTexture> = self
            .entries
            .iter()
            .map(|(_, t)| t.as_ref())
            .filter(|t| t.external_layout.is_some())
            .collect();
        if external.is_empty() {
            return None;
        }
        encode_vulkan_barrier_buffer(device, &external, true)
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    pub(crate) fn encode_acquire_barriers(
        &self,
        _device: &wgpu::Device,
    ) -> Option<wgpu::CommandBuffer> {
        None
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub(crate) fn encode_release_barriers(
        &self,
        device: &wgpu::Device,
    ) -> Option<wgpu::CommandBuffer> {
        let external: Vec<&ImportedGpuTexture> = self
            .entries
            .iter()
            .map(|(_, t)| t.as_ref())
            .filter(|t| t.external_layout.is_some())
            .collect();
        if external.is_empty() {
            return None;
        }
        encode_vulkan_barrier_buffer(device, &external, false)
    }

    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    pub(crate) fn encode_release_barriers(
        &self,
        _device: &wgpu::Device,
    ) -> Option<wgpu::CommandBuffer> {
        None
    }

    pub(crate) fn attach_completion(mut self, queue: &wgpu::Queue, atlas: &WgpuAtlas) {
        if self.entries.is_empty() {
            return;
        }
        self.registry
            .frames_submitted
            .fetch_add(1, Ordering::Relaxed);
        let registry = Arc::clone(&self.registry);
        let entries = std::mem::take(&mut self.entries);
        queue.on_submitted_work_done(move || {
            registry.complete_frame(entries);
        });
        #[cfg(not(target_family = "wasm"))]
        atlas.schedule_reclaim_poll();
    }
}

impl Drop for FrameExternalGuard {
    fn drop(&mut self) {
        // If `render_frame` exited early before `queue.submit`, decrement
        // `in_flight_gpu` so slots are never stranded.
        if !self.entries.is_empty() {
            let entries = std::mem::take(&mut self.entries);
            self.registry.complete_frame(entries);
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CheckerUniform {
    color_a: [f32; 4],
    color_b: [f32; 4],
    tile_px: f32,
    _pad: [f32; 3],
}

const CHECKERBOARD_WGSL: &str = r#"
struct Params {
    color_a: vec4<f32>,
    color_b: vec4<f32>,
    tile_px: f32,
};

@group(0) @binding(0) var<uniform> params: Params;

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    return vec4<f32>(pos[idx], 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let cx = u32(floor(pos.x / params.tile_px));
    let cy = u32(floor(pos.y / params.tile_px));
    if (((cx + cy) & 1u) == 0u) {
        return params.color_a;
    }
    return params.color_b;
}
"#;

fn render_checkerboard_on_gpu(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target_view: &wgpu::TextureView,
    tile_px: u32,
    color_a_rgba: [f32; 4],
    color_b_rgba: [f32; 4],
) {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("omasium_checkerboard_shader"),
        source: wgpu::ShaderSource::Wgsl(CHECKERBOARD_WGSL.into()),
    });
    let uniform = CheckerUniform {
        color_a: color_a_rgba,
        color_b: color_b_rgba,
        tile_px: tile_px as f32,
        _pad: [0.0; 3],
    };
    let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("omasium_checkerboard_params"),
        size: std::mem::size_of::<CheckerUniform>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&uniform_buffer, 0, bytemuck::bytes_of(&uniform));

    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("omasium_checkerboard_bgl"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: std::num::NonZeroU64::new(
                    std::mem::size_of::<CheckerUniform>() as u64,
                ),
            },
            count: None,
        }],
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("omasium_checkerboard_bg"),
        layout: &bind_group_layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: uniform_buffer.as_entire_binding(),
        }],
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("omasium_checkerboard_pl"),
        bind_group_layouts: &[Some(&bind_group_layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("omasium_checkerboard_pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Bgra8Unorm,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("omasium_checkerboard_encoder"),
    });
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("omasium_checkerboard_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            depth_stencil_attachment: None,
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
    queue.submit(std::iter::once(encoder.finish()));
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn encode_vulkan_barrier_buffer(
    device: &wgpu::Device,
    textures: &[&ImportedGpuTexture],
    acquire: bool,
) -> Option<wgpu::CommandBuffer> {
    use ash::vk;

    unsafe {
        let hal_device = device.as_hal::<wgpu::hal::api::Vulkan>()?;
        let raw_device = hal_device.raw_device();
        let queue_family = hal_device.queue_family_index();
        let external_queue_family = if hal_device
            .enabled_device_extensions()
            .contains(&ash::ext::queue_family_foreign::NAME)
        {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else {
            vk::QUEUE_FAMILY_EXTERNAL
        };
        let (src_qf, dst_qf) = if acquire {
            (external_queue_family, queue_family)
        } else {
            (queue_family, external_queue_family)
        };
        let mut barriers = Vec::with_capacity(textures.len());
        for tex in textures {
            let Some(hal_tex) = tex.texture.as_hal::<wgpu::hal::api::Vulkan>() else {
                continue;
            };
            let (old_layout, new_layout, src_access, dst_access) = match (acquire, tex.external_layout)
            {
                (true, Some(ExternalImageLayout::General)) => (
                    vk::ImageLayout::GENERAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_READ,
                ),
                (true, Some(ExternalImageLayout::ShaderReadOnlyOptimal)) => (
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_READ,
                ),
                (false, Some(ExternalImageLayout::General)) => (
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::ImageLayout::GENERAL,
                    vk::AccessFlags::SHADER_READ,
                    vk::AccessFlags::empty(),
                ),
                (false, Some(ExternalImageLayout::ShaderReadOnlyOptimal)) => (
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::SHADER_READ,
                    vk::AccessFlags::empty(),
                ),
                _ => continue,
            };
            barriers.push(
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(src_access)
                    .dst_access_mask(dst_access)
                    .old_layout(old_layout)
                    .new_layout(new_layout)
                    .src_queue_family_index(src_qf)
                    .dst_queue_family_index(dst_qf)
                    .image(hal_tex.raw_handle())
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
            );
        }
        if barriers.is_empty() {
            return None;
        }
        let (src_stage, dst_stage) = if acquire {
            (
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            )
        } else {
            (
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            )
        };
        // Use a dedicated CommandEncoder solely for raw HAL barrier recording so
        // wgpu's encoder never mixes raw HAL commands with high-level passes.
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some(if acquire {
                "omasium_external_acquire"
            } else {
                "omasium_external_release"
            }),
        });
        let mut recorded = false;
        encoder.as_hal_mut::<wgpu::hal::api::Vulkan, _, _>(|hal_encoder| {
            if let Some(hal_encoder) = hal_encoder {
                raw_device.cmd_pipeline_barrier(
                    hal_encoder.raw_handle(),
                    src_stage,
                    dst_stage,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &barriers,
                );
                recorded = true;
            }
        });
        recorded.then(|| encoder.finish())
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn query_capabilities(
    adapter: Option<&wgpu::Adapter>,
    device: &wgpu::Device,
) -> GpuSurfaceCapabilities {
    use ash::{ext, khr, vk};

    let (device_name, driver_name, driver_info, backend, is_software_emulated) = adapter
        .map(|a| {
            let info = a.get_info();
            (
                info.name,
                info.driver,
                info.driver_info,
                format!("{:?}", info.backend),
                info.device_type == wgpu::DeviceType::Cpu,
            )
        })
        .unwrap_or_else(|| {
            (
                "Unknown".to_string(),
                String::new(),
                String::new(),
                "Unknown".to_string(),
                true,
            )
        });
    let max_texture_dimension_2d = device.limits().max_texture_dimension_2d;

    let mut caps = GpuSurfaceCapabilities {
        device_name,
        driver_name,
        driver_info,
        backend,
        is_software_emulated,
        max_texture_dimension_2d,
        device_identity: None,
        has_external_memory_fd: false,
        has_external_memory_dma_buf: false,
        has_drm_format_modifier: false,
        has_external_semaphore_fd: false,
        has_queue_family_foreign: false,
        supported_bgra8_modifiers: Vec::new(),
        missing_guarantees: Vec::new(),
    };

    if caps.is_software_emulated {
        caps.missing_guarantees.push(format!(
            "GPUI selected software adapter ({}); hardware DMA-BUF acceleration unavailable",
            caps.device_name
        ));
    }

    unsafe {
        let Some(hal_device) = device.as_hal::<wgpu::hal::api::Vulkan>() else {
            caps.missing_guarantees.push(format!(
                "GPUI renderer backend is {} instead of Vulkan",
                caps.backend
            ));
            if let Some(reason) = crate::wgpu_context::last_vulkan_surface_error() {
                caps.missing_guarantees.push(reason);
            }
            return caps;
        };

        let enabled = hal_device.enabled_device_extensions();
        caps.has_external_memory_fd = enabled.contains(&khr::external_memory_fd::NAME);
        caps.has_external_memory_dma_buf = enabled.contains(&ext::external_memory_dma_buf::NAME);
        caps.has_drm_format_modifier = enabled.contains(&ext::image_drm_format_modifier::NAME);
        caps.has_external_semaphore_fd = enabled.contains(&khr::external_semaphore_fd::NAME);
        caps.has_queue_family_foreign = enabled.contains(&ext::queue_family_foreign::NAME);

        if !caps.has_external_memory_fd {
            caps.missing_guarantees
                .push("VK_KHR_external_memory_fd not enabled on GPUI Vulkan device".into());
        }
        if !caps.has_external_memory_dma_buf {
            caps.missing_guarantees
                .push("VK_EXT_external_memory_dma_buf not enabled on GPUI Vulkan device".into());
        }
        if !caps.has_drm_format_modifier {
            caps.missing_guarantees
                .push("VK_EXT_image_drm_format_modifier not enabled on GPUI Vulkan device".into());
        }
        if !caps.has_external_semaphore_fd {
            caps.missing_guarantees.push(
                "VK_KHR_external_semaphore_fd is not enabled by pinned wgpu-hal 31.0.1; GPU-side sync_file semaphore wait is unavailable (consumer waits off-UI-thread via poll or requires ProducerCompleted)"
                    .into(),
            );
        }

        let raw_instance = hal_device.shared_instance().raw_instance();
        let phys = hal_device.raw_physical_device();

        let mut id_props = vk::PhysicalDeviceIDProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
        raw_instance.get_physical_device_properties2(phys, &mut props2);
        caps.device_identity = Some(VulkanDeviceIdentity {
            vendor_id: props2.properties.vendor_id,
            device_id: props2.properties.device_id,
            device_uuid: id_props.device_uuid,
            driver_uuid: id_props.driver_uuid,
        });

        if caps.has_drm_format_modifier && caps.has_external_memory_dma_buf {
            let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut fmt_props = vk::FormatProperties2::default().push_next(&mut mod_list);
            raw_instance.get_physical_device_format_properties2(
                phys,
                vk::Format::B8G8R8A8_UNORM,
                &mut fmt_props,
            );
            let count = mod_list.drm_format_modifier_count as usize;
            if count > 0 {
                let mut mods = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
                let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default()
                    .drm_format_modifier_properties(&mut mods);
                let mut fmt_props = vk::FormatProperties2::default().push_next(&mut mod_list);
                raw_instance.get_physical_device_format_properties2(
                    phys,
                    vk::Format::B8G8R8A8_UNORM,
                    &mut fmt_props,
                );
                for prop in mods {
                    if !(1..=MAX_DMABUF_PLANES as u32).contains(&prop.drm_format_modifier_plane_count)
                    {
                        continue;
                    }
                    if !prop
                        .drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
                    {
                        continue;
                    }
                    let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                    let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                        .drm_format_modifier(prop.drm_format_modifier)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE);
                    let image_info = vk::PhysicalDeviceImageFormatInfo2::default()
                        .format(vk::Format::B8G8R8A8_UNORM)
                        .ty(vk::ImageType::TYPE_2D)
                        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                        .usage(vk::ImageUsageFlags::SAMPLED)
                        .push_next(&mut ext_info)
                        .push_next(&mut mod_info);
                    let mut ext_props = vk::ExternalImageFormatProperties::default();
                    let (ok, max_extent) = {
                        let mut image_props =
                            vk::ImageFormatProperties2::default().push_next(&mut ext_props);
                        let ok = raw_instance
                            .get_physical_device_image_format_properties2(
                                phys,
                                &image_info,
                                &mut image_props,
                            )
                            .is_ok();
                        (ok, image_props.image_format_properties.max_extent)
                    };
                    let importable = ok
                        && ext_props
                            .external_memory_properties
                            .external_memory_features
                            .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE);
                    caps.supported_bgra8_modifiers.push(DrmModifierCapability {
                        modifier: prop.drm_format_modifier,
                        plane_count: prop.drm_format_modifier_plane_count,
                        sampled_importable: importable,
                        max_width: max_extent.width,
                        max_height: max_extent.height,
                    });
                }
            }
        }
    }

    caps
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn query_capabilities(
    _adapter: Option<&wgpu::Adapter>,
    device: &wgpu::Device,
) -> GpuSurfaceCapabilities {
    GpuSurfaceCapabilities {
        device_name: "Unsupported OS".into(),
        driver_name: String::new(),
        driver_info: String::new(),
        backend: "NonLinux".into(),
        is_software_emulated: true,
        max_texture_dimension_2d: device.limits().max_texture_dimension_2d,
        device_identity: None,
        has_external_memory_fd: false,
        has_external_memory_dma_buf: false,
        has_drm_format_modifier: false,
        has_external_semaphore_fd: false,
        has_queue_family_foreign: false,
        supported_bgra8_modifiers: Vec::new(),
        missing_guarantees: vec!["DMA-BUF external surfaces are Linux-only".into()],
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn wait_acquire_sync_file(fd: OwnedFd, timeout_ms: i32) -> std::result::Result<(), SurfaceImportError> {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(0) as u64);
    loop {
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, remaining) };
        if rc > 0 {
            if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                return Err(SurfaceImportError::AcquireFenceFailed(format!(
                    "poll returned revents {:#x}",
                    pfd.revents
                )));
            }
            return Ok(());
        }
        if rc == 0 {
            return Err(SurfaceImportError::AcquireFenceFailed(format!(
                "timed out after {timeout_ms} ms"
            )));
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(SurfaceImportError::AcquireFenceFailed(err.to_string()));
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn planes_share_backing_inode(planes: &[DmabufPlaneImport]) -> bool {
    use std::os::fd::AsRawFd;

    let Some(first) = planes.first() else {
        return false;
    };
    let stat_key = |fd: i32| -> Option<(u64, u64)> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } == 0 {
            #[allow(clippy::unnecessary_cast)]
            return Some((st.st_dev as u64, st.st_ino as u64));
        }
        None
    };
    let Some(base) = stat_key(first.fd.as_raw_fd()) else {
        return false;
    };
    planes
        .iter()
        .skip(1)
        .all(|p| stat_key(p.fd.as_raw_fd()) == Some(base))
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn find_vk_memory_type(
    mem_props: &ash::vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
) -> Option<u32> {
    (0..mem_props.memory_type_count).find(|&i| (type_bits & (1u32 << i)) != 0)
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn import_multi_plane_dmabuf_on_device(
    adapter: Option<&wgpu::Adapter>,
    device: &wgpu::Device,
    device_generation: u64,
    mut import: MultiPlaneDmabufImport,
) -> std::result::Result<Arc<ImportedGpuTexture>, SurfaceImportError> {
    use ash::{khr, vk};
    use std::os::fd::{AsRawFd, IntoRawFd};

    if let Some(fence_fd) = import.acquire_fence.take() {
        wait_acquire_sync_file(fence_fd, 250)?;
    }

    let caps = query_capabilities(adapter, device);
    if caps.is_software_emulated {
        return Err(SurfaceImportError::SoftwareAdapterUnsupported(
            caps.device_name,
        ));
    }
    if caps.device_identity.is_none() {
        return Err(SurfaceImportError::NonVulkanBackend(caps.backend));
    }
    if !caps.has_external_memory_fd {
        return Err(SurfaceImportError::MissingExtension(
            "VK_KHR_external_memory_fd",
        ));
    }
    if !caps.has_external_memory_dma_buf {
        return Err(SurfaceImportError::MissingExtension(
            "VK_EXT_external_memory_dma_buf",
        ));
    }
    if !caps.has_drm_format_modifier {
        return Err(SurfaceImportError::MissingExtension(
            "VK_EXT_image_drm_format_modifier",
        ));
    }
    if let (Some(expected), Some(actual)) = (
        import.expected_device_uuid,
        caps.device_identity.map(|id| id.device_uuid),
    ) && expected != actual
    {
        return Err(SurfaceImportError::DeviceMismatch { expected, actual });
    }
    if import.drm_modifier == DRM_FORMAT_MOD_INVALID {
        return Err(SurfaceImportError::InvalidModifier(import.drm_modifier));
    }
    let Some(mod_cap) = caps.supports_modifier(import.drm_modifier) else {
        return Err(SurfaceImportError::UnsupportedModifier(import.drm_modifier));
    };
    if import.planes.is_empty()
        || import.planes.len() > MAX_DMABUF_PLANES
        || import.planes.len() != mod_cap.plane_count as usize
    {
        return Err(SurfaceImportError::UnsupportedPlaneCount {
            expected: mod_cap.plane_count,
            actual: import.planes.len(),
        });
    }
    let max_dim = caps
        .max_texture_dimension_2d
        .min(mod_cap.max_width)
        .min(mod_cap.max_height);
    if import.width == 0 || import.height == 0 || import.width > max_dim || import.height > max_dim {
        return Err(SurfaceImportError::InvalidDimensions {
            width: import.width,
            height: import.height,
            max_dimension: max_dim,
        });
    }
    let min_row_bytes = u64::from(import.width) * 4;
    let p0 = &import.planes[0];
    if p0.stride == 0
        || (import.drm_modifier == DRM_FORMAT_MOD_LINEAR && p0.stride < min_row_bytes)
    {
        return Err(SurfaceImportError::InvalidPlaneLayout(format!(
            "plane 0 stride {} smaller than minimum row bytes {}",
            p0.stride, min_row_bytes
        )));
    }
    let required_p0 = p0
        .stride
        .checked_mul(u64::from(import.height))
        .and_then(|bytes| bytes.checked_add(p0.offset))
        .ok_or_else(|| SurfaceImportError::InvalidPlaneLayout("plane 0 byte range overflow".into()))?;
    if p0.size_bytes > 0 && p0.size_bytes < required_p0 {
        return Err(SurfaceImportError::InvalidPlaneLayout(format!(
            "plane 0 reported size {} < required {} (offset {} + stride {} * height {})",
            p0.size_bytes, required_p0, p0.offset, p0.stride, import.height
        )));
    }
    for (idx, plane) in import.planes.iter().enumerate().skip(1) {
        if plane.stride == 0 {
            return Err(SurfaceImportError::InvalidPlaneLayout(format!(
                "aux plane {idx} has zero stride"
            )));
        }
        if plane.size_bytes > 0 && plane.offset >= plane.size_bytes {
            return Err(SurfaceImportError::InvalidPlaneLayout(format!(
                "aux plane {idx} offset {} >= size {}",
                plane.offset, plane.size_bytes
            )));
        }
    }

    let extent = wgpu::Extent3d {
        width: import.width,
        height: import.height,
        depth_or_array_layers: 1,
    };
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: Some("omasium_dmabuf_surface"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUses::RESOURCE,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: vec![],
        texture_binding_view_dimension: None,
    };
    let wgpu_desc = wgpu::TextureDescriptor {
        label: Some("omasium_dmabuf_surface"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    };

    // Fast path for single-plane DMA-BUFs (e.g. Apple M-series twiddled, Intel Y/Tile4, linear).
    if import.planes.len() == 1 {
        let p0 = import.planes.pop().unwrap();
        let texture = unsafe {
            let hal_device = device
                .as_hal::<wgpu::hal::api::Vulkan>()
                .ok_or_else(|| SurfaceImportError::NonVulkanBackend(caps.backend.clone()))?;
            let hal_texture = hal_device
                .texture_from_dmabuf_fd(
                    p0.fd,
                    &hal_desc,
                    import.drm_modifier,
                    p0.stride,
                    p0.offset,
                )
                .map_err(|err| SurfaceImportError::VulkanImportFailed(err.to_string()))?;
            device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
                hal_texture,
                &wgpu_desc,
                wgpu::TextureUses::RESOURCE,
                true,
            )
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        return Ok(Arc::new(ImportedGpuTexture {
            texture,
            view,
            width: import.width,
            height: import.height,
            device_generation,
            external_layout: Some(import.layout),
        }));
    }

    // Multi-plane (`2..=4`) explicit DRM format modifier Vulkan import (Intel CCS, AMD DCC).
    const PLANE_ASPECTS: [vk::ImageAspectFlags; MAX_DMABUF_PLANES] = [
        vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
    ];
    let same_backing = planes_share_backing_inode(&import.planes);
    let disjoint = !same_backing;
    let plane_layouts: Vec<vk::SubresourceLayout> = import
        .planes
        .iter()
        .map(|p| vk::SubresourceLayout {
            offset: p.offset,
            row_pitch: p.stride,
            size: 0,
            array_pitch: 0,
            depth_pitch: 0,
        })
        .collect();

    let texture = unsafe {
        let hal_device = device
            .as_hal::<wgpu::hal::api::Vulkan>()
            .ok_or_else(|| SurfaceImportError::NonVulkanBackend(caps.backend.clone()))?;
        let raw_instance = hal_device.shared_instance().raw_instance();
        let raw_device = hal_device.raw_device();
        let phys = hal_device.raw_physical_device();
        let mem_props = raw_instance.get_physical_device_memory_properties(phys);
        let ext_mem_fd = khr::external_memory_fd::Device::new(raw_instance, raw_device);

        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(import.drm_modifier)
            .plane_layouts(&plane_layouts);
        let mut image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width: import.width,
                height: import.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_image_info)
            .push_next(&mut mod_explicit);
        if disjoint {
            image_info = image_info.flags(vk::ImageCreateFlags::DISJOINT);
        }

        let vk_image = raw_device
            .create_image(&image_info, None)
            .map_err(|e| SurfaceImportError::VulkanImportFailed(format!("vkCreateImage: {e:?}")))?;

        let mut memories: Vec<vk::DeviceMemory> = Vec::with_capacity(if disjoint {
            import.planes.len()
        } else {
            1
        });

        let bind_result: std::result::Result<(), SurfaceImportError> = if !disjoint {
            let mem_reqs = raw_device.get_image_memory_requirements(vk_image);
            let plane0 = import.planes.remove(0);
            // Remaining planes share the same backing inode; drop their duplicate fds cleanly.
            drop(import.planes);

            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            ext_mem_fd
                .get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    plane0.fd.as_raw_fd(),
                    &mut fd_props,
                )
                .map_err(|e| {
                    SurfaceImportError::VulkanImportFailed(format!(
                        "vkGetMemoryFdPropertiesKHR: {e:?}"
                    ))
                })?;
            let mem_type = find_vk_memory_type(
                &mem_props,
                mem_reqs.memory_type_bits & fd_props.memory_type_bits,
            )
            .ok_or_else(|| {
                SurfaceImportError::VulkanImportFailed(
                    "no compatible Vulkan memory type for shared multi-plane DMA-BUF".into(),
                )
            })?;
            let raw_fd = plane0.fd.into_raw_fd();
            let mut import_mem = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(raw_fd);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(vk_image);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(mem_reqs.size)
                .memory_type_index(mem_type)
                .push_next(&mut import_mem)
                .push_next(&mut dedicated);
            let mem = match raw_device.allocate_memory(&alloc_info, None) {
                Ok(m) => m,
                Err(e) => {
                    libc::close(raw_fd);
                    return Err({
                        raw_device.destroy_image(vk_image, None);
                        SurfaceImportError::VulkanImportFailed(format!(
                            "vkAllocateMemory(shared multi-plane): {e:?}"
                        ))
                    });
                }
            };
            memories.push(mem);
            raw_device.bind_image_memory(vk_image, mem, 0).map_err(|e| {
                SurfaceImportError::VulkanImportFailed(format!("vkBindImageMemory: {e:?}"))
            })
        } else {
            let mut plane_infos = Vec::with_capacity(import.planes.len());
            for (idx, plane) in import.planes.into_iter().enumerate() {
                let mut plane_req_info =
                    vk::ImagePlaneMemoryRequirementsInfo::default().plane_aspect(PLANE_ASPECTS[idx]);
                let req_info = vk::ImageMemoryRequirementsInfo2::default()
                    .image(vk_image)
                    .push_next(&mut plane_req_info);
                let mut mem_reqs2 = vk::MemoryRequirements2::default();
                raw_device.get_image_memory_requirements2(&req_info, &mut mem_reqs2);
                let mem_reqs = mem_reqs2.memory_requirements;

                let mut fd_props = vk::MemoryFdPropertiesKHR::default();
                if let Err(e) = ext_mem_fd.get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    plane.fd.as_raw_fd(),
                    &mut fd_props,
                ) {
                    for m in memories {
                        raw_device.free_memory(m, None);
                    }
                    raw_device.destroy_image(vk_image, None);
                    return Err(SurfaceImportError::VulkanImportFailed(format!(
                        "vkGetMemoryFdPropertiesKHR(plane {idx}): {e:?}"
                    )));
                }
                let Some(mem_type) = find_vk_memory_type(
                    &mem_props,
                    mem_reqs.memory_type_bits & fd_props.memory_type_bits,
                ) else {
                    for m in memories {
                        raw_device.free_memory(m, None);
                    }
                    raw_device.destroy_image(vk_image, None);
                    return Err(SurfaceImportError::VulkanImportFailed(format!(
                        "no compatible Vulkan memory type for disjoint plane {idx}"
                    )));
                };
                let raw_fd = plane.fd.into_raw_fd();
                let mut import_mem = vk::ImportMemoryFdInfoKHR::default()
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                    .fd(raw_fd);
                let alloc_info = vk::MemoryAllocateInfo::default()
                    .allocation_size(mem_reqs.size)
                    .memory_type_index(mem_type)
                    .push_next(&mut import_mem);
                let mem = match raw_device.allocate_memory(&alloc_info, None) {
                    Ok(m) => m,
                    Err(e) => {
                        libc::close(raw_fd);
                        for m in memories {
                            raw_device.free_memory(m, None);
                        }
                        raw_device.destroy_image(vk_image, None);
                        return Err(SurfaceImportError::VulkanImportFailed(format!(
                            "vkAllocateMemory(plane {idx}): {e:?}"
                        )));
                    }
                };
                memories.push(mem);
                plane_infos.push(vk::BindImagePlaneMemoryInfo::default().plane_aspect(PLANE_ASPECTS[idx]));
            }
            let bind_infos: Vec<vk::BindImageMemoryInfo<'_>> = memories
                .iter()
                .zip(plane_infos.iter_mut())
                .map(|(&mem, plane_info)| {
                    vk::BindImageMemoryInfo::default()
                        .image(vk_image)
                        .memory(mem)
                        .memory_offset(0)
                        .push_next(plane_info)
                })
                .collect();
            raw_device.bind_image_memory2(&bind_infos).map_err(|e| {
                SurfaceImportError::VulkanImportFailed(format!("vkBindImageMemory2: {e:?}"))
            })
        };

        if let Err(err) = bind_result {
            for mem in memories {
                raw_device.free_memory(mem, None);
            }
            raw_device.destroy_image(vk_image, None);
            return Err(err);
        }

        let drop_device = raw_device.clone();
        let drop_cb: wgpu::hal::DropCallback = Box::new(move || {
            drop_device.destroy_image(vk_image, None);
            for mem in memories {
                drop_device.free_memory(mem, None);
            }
        });
        let hal_texture = hal_device.texture_from_raw(
            vk_image,
            &hal_desc,
            Some(drop_cb),
            wgpu::hal::vulkan::TextureMemory::External,
        );
        device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
            hal_texture,
            &wgpu_desc,
            wgpu::TextureUses::RESOURCE,
            true,
        )
    };
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    Ok(Arc::new(ImportedGpuTexture {
        texture,
        view,
        width: import.width,
        height: import.height,
        device_generation,
        external_layout: Some(import.layout),
    }))
}

/// Offscreen renderer wrapping GPUI's real `WgpuContext`, `WgpuAtlas`, and
/// `WgpuRendererCore` for deterministic verification (tests and `--check-surface`).
#[cfg(not(target_family = "wasm"))]
pub struct OffscreenSurfaceRenderer {
    context: WgpuContext,
    core: crate::wgpu_renderer::WgpuRendererCore,
    target_format: wgpu::TextureFormat,
}

#[cfg(not(target_family = "wasm"))]
impl OffscreenSurfaceRenderer {
    pub fn new() -> Result<Self> {
        let (context, target_format) = WgpuContext::new_headless_for_surface_check()?;
        let atlas = Arc::new(WgpuAtlas::from_context(&context));
        let core = crate::wgpu_renderer::WgpuRendererCore::new_for_offscreen(
            &context,
            atlas,
            target_format,
        );
        Ok(Self {
            context,
            core,
            target_format,
        })
    }

    pub fn atlas(&self) -> &Arc<WgpuAtlas> {
        self.core.atlas()
    }

    pub fn external_surfaces(&self) -> &Arc<ExternalSurfaceRegistry> {
        self.core.atlas().external_surfaces()
    }

    pub fn capabilities(&self) -> GpuSurfaceCapabilities {
        self.external_surfaces().capabilities()
    }

    /// Renders `scene` into an offscreen target of `width x height` and reads
    /// back RGBA8 pixels (row-major, top-to-bottom). Only for verification runs.
    pub fn render_scene_rgba(&mut self, scene: &Scene, width: u32, height: u32) -> Result<Vec<u8>> {
        let texture = self.context.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("omasium_offscreen_target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let size = Size {
            width: DevicePixels(width as i32),
            height: DevicePixels(height as i32),
        };
        self.core
            .render_frame_for_offscreen(scene, &view, size, wgpu::Color::TRANSPARENT)?;

        let bytes_per_row = (width * 4).div_ceil(256) * 256;
        let readback = self.context.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("omasium_offscreen_readback"),
            size: u64::from(bytes_per_row) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder =
            self.context
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("omasium_offscreen_copy"),
                });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.context.queue.submit(std::iter::once(encoder.finish()));

        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = self.context.device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv()
            .context("readback channel closed")?
            .context("failed to map offscreen readback buffer")?;

        let mapped = slice
            .get_mapped_range()
            .context("failed to get mapped readback range")?;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        let is_bgra = self.target_format == wgpu::TextureFormat::Bgra8Unorm;
        for row in 0..height as usize {
            let start = row * bytes_per_row as usize;
            let row_slice = &mapped[start..start + (width as usize * 4)];
            if is_bgra {
                for px in row_slice.chunks_exact(4) {
                    rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                }
            } else {
                rgba.extend_from_slice(row_slice);
            }
        }
        drop(mapped);
        readback.unmap();
        Ok(rgba)
    }

    /// Renders `scene` into an offscreen target and submits without blocking
    /// for completion, returning immediately so tests can verify deferred
    /// release until GPU completion.
    pub fn render_scene_async(&mut self, scene: &Scene, width: u32, height: u32) -> Result<()> {
        let texture = self.context.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("omasium_offscreen_async_target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let size = Size {
            width: DevicePixels(width as i32),
            height: DevicePixels(height as i32),
        };
        self.core
            .render_frame_for_offscreen(scene, &view, size, wgpu::Color::TRANSPARENT)
    }
}
