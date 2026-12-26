//! Omasium's external GPU surfaces, imported and drawn by Rune.
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use anyhow::Result;
use gpui::rune::native_surface::linux::{
    DRM_FORMAT_ARGB8888, DmabufBuffer, DmabufPlane, device_uuid, import_formats,
};
use gpui::surfaces::{self, Source};
use gpui::{ImageId, Window};

/// Rune reports no limit per modifier; this is Vulkan's 2D limit on every GPU Omasium supports.
const MAX_SIDE: u32 = 16_384;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceReleaseReason {
    GpuCompleted,
    DeviceLost,
    Destroyed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VulkanDeviceIdentity {
    pub vendor_id: u32,
    pub device_id: u32,
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrmModifierCapability {
    pub modifier: u64,
    pub plane_count: u32,
    pub sampled_importable: bool,
    pub max_width: u32,
    pub max_height: u32,
}
#[derive(Clone, Debug)]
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
#[derive(Debug)]
pub struct DmabufPlaneImport {
    pub fd: OwnedFd,
    pub stride: u64,
    pub offset: u64,
}
/// A BGRA8888 picture in one to four memory planes. Intel's CCS and AMD's DCC keep their
/// compression data in the later ones.
#[derive(Debug)]
pub struct DmabufImport {
    pub planes: Vec<DmabufPlaneImport>,
    pub width: u32,
    pub height: u32,
    pub drm_modifier: u64,
    pub expected_device_uuid: Option<[u8; 16]>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceImportError {
    DeviceMismatch,
    InvalidPlaneLayout(String),
    VulkanImportFailed(String),
}
impl std::fmt::Display for SurfaceImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceMismatch => write!(f, "producer GPU device UUID does not match Rune's"),
            Self::InvalidPlaneLayout(why) => write!(f, "invalid plane layout: {why}"),
            Self::VulkanImportFailed(why) => write!(f, "Vulkan DMA-BUF import failed: {why}"),
        }
    }
}
impl std::error::Error for SurfaceImportError {}

pub struct ImportedGpuTexture {
    source: Source,
    generation: u64,
}
impl ImportedGpuTexture {
    pub fn width(&self) -> u32 {
        self.source.size()[0]
    }
    pub fn height(&self) -> u32 {
        self.source.size()[1]
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExternalSurfaceCounters {
    pub cpu_upload_bytes: u64,
    pub frames_submitted: u64,
    pub gpu_completions: u64,
    pub active_bindings: usize,
    pub device_generation: u64,
}

type ReleaseCallback = Box<dyn FnOnce(SurfaceReleaseReason) + Send>;
/// Hears of a lost device for as long as someone holds it.
pub type LostListener = Arc<OnLost>;
type OnLost = dyn Fn(u64) + Send + Sync;

/// How long new pages start in software after Rune first failed to draw a buffer. It may have been a
/// GPU out of memory, or one that will never do, so each time it happens again is four times as
/// long.
const RETRY: Duration = Duration::from_secs(30);

/// Why Rune couldn't draw a buffer it had accepted. It imports only when it first draws one.
#[derive(Default)]
struct Failures {
    count: u32,
    last: Option<(Instant, String)>,
}
impl Failures {
    fn add(&mut self, now: Instant, reason: String) {
        self.count += 1;
        self.last = Some((now, reason));
    }
    /// What keeps buffers from being drawn at `now`, if anything.
    fn reason(&self, now: Instant) -> Option<String> {
        let (at, reason) = self.last.as_ref()?;
        let wait = RETRY.saturating_mul(4u32.saturating_pow(self.count - 1));
        (now.saturating_duration_since(*at) < wait).then(|| reason.clone())
    }
}

/// One for the process: Rune draws every window on the same device.
#[derive(Default)]
pub struct ExternalSurfaceRegistry {
    /// Rises when every import has to be made again.
    generation: AtomicU64,
    uploaded: AtomicU64,
    submitted: AtomicU64,
    completed: Arc<AtomicU64>,
    failures: Mutex<Failures>,
    lost: Mutex<Vec<Weak<OnLost>>>,
}
static REGISTRY: LazyLock<Arc<ExternalSurfaceRegistry>> = LazyLock::new(Arc::default);
fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn surface_registry_for_window(_: &Window) -> Option<Arc<ExternalSurfaceRegistry>> {
    Some(REGISTRY.clone())
}

impl ExternalSurfaceRegistry {
    pub fn device_generation(&self) -> u64 {
        self.generation.load(Relaxed)
    }
    /// Calls `listener` when the device is lost, until the result is dropped.
    #[must_use]
    pub fn on_device_lost(&self, listener: impl Fn(u64) + Send + Sync + 'static) -> LostListener {
        let listener: LostListener = Arc::new(listener);
        let mut lost = lock(&self.lost);
        lost.retain(|other| other.strong_count() > 0);
        lost.push(Arc::downgrade(&listener));
        listener
    }
    /// Whether Rune ever failed to draw a buffer it had accepted.
    pub fn has_failed(&self) -> bool {
        lock(&self.failures).count > 0
    }
    fn broken(&self) -> Option<String> {
        lock(&self.failures).reason(Instant::now())
    }
    pub fn counters(&self) -> ExternalSurfaceCounters {
        ExternalSurfaceCounters {
            cpu_upload_bytes: self.uploaded.load(Relaxed),
            frames_submitted: self.submitted.load(Relaxed),
            gpu_completions: self.completed.load(Relaxed),
            active_bindings: surfaces::count(),
            device_generation: self.device_generation(),
        }
    }
    pub fn capabilities(&self) -> GpuSurfaceCapabilities {
        // Without an adapter the window is on Rune's CPU renderer, which draws no dmabufs.
        let adapter = surfaces::adapter();
        let modifiers: Vec<_> = import_formats()
            .into_iter()
            .filter(|_| adapter.is_some())
            .filter(|&(fourcc, _)| fourcc == DRM_FORMAT_ARGB8888)
            // Rune lists no plane counts. The helper draws on the same GPU and picks from these
            // only what it finds to have one plane there.
            .map(|(_, modifier)| DrmModifierCapability {
                modifier,
                plane_count: 1,
                sampled_importable: true,
                max_width: MAX_SIDE,
                max_height: MAX_SIDE,
            })
            .collect();
        let importable = !modifiers.is_empty();
        let adapter = adapter.unwrap_or_default();
        let mut missing_guarantees = Vec::new();
        if !importable {
            missing_guarantees.push("Rune's GPU imports no BGRA8 DMA-BUF".to_owned());
        }
        let broken = self.broken();
        let works = broken.is_none();
        missing_guarantees.extend(broken);
        GpuSurfaceCapabilities {
            device_name: adapter.device_name,
            driver_name: adapter.driver_name,
            driver_info: adapter.driver_info,
            backend: "Vulkan".into(),
            is_software_emulated: adapter.is_software_emulated,
            max_texture_dimension_2d: MAX_SIDE,
            device_identity: device_uuid().map(|device_uuid| VulkanDeviceIdentity {
                vendor_id: 0,
                device_id: 0,
                device_uuid,
                driver_uuid: [0; 16],
            }),
            has_external_memory_fd: importable,
            has_external_memory_dma_buf: importable,
            has_drm_format_modifier: importable,
            has_external_semaphore_fd: importable,
            has_queue_family_foreign: importable,
            supported_bgra8_modifiers: if works { modifiers } else { Vec::new() },
            missing_guarantees,
        }
    }
    pub fn import_dmabuf(
        &self,
        import: DmabufImport,
    ) -> Result<Arc<ImportedGpuTexture>, SurfaceImportError> {
        if let Some(reason) = self.broken() {
            return Err(SurfaceImportError::VulkanImportFailed(reason));
        }
        // Rune has no device until its first window.
        if let (Some(expected), Some(own)) = (import.expected_device_uuid, device_uuid())
            && expected != own
        {
            return Err(SurfaceImportError::DeviceMismatch);
        }
        let narrow = |value: u64| {
            u32::try_from(value).map_err(|_| {
                SurfaceImportError::InvalidPlaneLayout(format!("{value} is out of range"))
            })
        };
        let planes = import
            .planes
            .into_iter()
            .map(|plane| {
                Ok(DmabufPlane {
                    fd: plane.fd,
                    offset: narrow(plane.offset)?,
                    stride: narrow(plane.stride)?,
                    modifier: import.drm_modifier,
                })
            })
            .collect::<Result<_, SurfaceImportError>>()?;
        let size = [import.width, import.height];
        let buffer = DmabufBuffer::from_planes(planes, size, DRM_FORMAT_ARGB8888)
            .map_err(SurfaceImportError::VulkanImportFailed)?;
        Ok(Arc::new(ImportedGpuTexture {
            source: Source::Dmabuf(Arc::new(buffer)),
            generation: self.device_generation(),
        }))
    }
    /// A checkerboard to show that external surfaces work. Rune hands out no device to draw one on
    /// the GPU with, so its pixels are uploaded once.
    pub fn create_synthetic_checkerboard(
        &self,
        width: u32,
        height: u32,
        tile: u32,
        a: [f32; 4],
        b: [f32; 4],
    ) -> Result<Arc<ImportedGpuTexture>> {
        anyhow::ensure!(width > 0 && height > 0 && tile > 0, "empty checkerboard");
        let [a, b] = [a, b].map(|[r, g, b, a]| [b, g, r, a].map(|v| (v * 255.0).round() as u8));
        let bgra: Arc<[u8]> = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x / tile + y / tile).is_multiple_of(2)))
            .flat_map(|even| if even { a } else { b })
            .collect();
        self.uploaded.fetch_add(bgra.len() as u64, Relaxed);
        Ok(Arc::new(ImportedGpuTexture {
            source: Source::Pixels {
                size: [width, height],
                bgra,
            },
            generation: self.device_generation(),
        }))
    }
    /// Shows `texture` wherever image `id` is painted. `on_released` runs once the image was
    /// dropped and the GPU is done with it.
    pub fn bind_surface(
        &self,
        id: ImageId,
        texture: Arc<ImportedGpuTexture>,
        on_released: Option<ReleaseCallback>,
    ) -> Result<()> {
        let generation = self.device_generation();
        anyhow::ensure!(
            texture.generation == generation,
            "texture of an earlier device"
        );
        self.submitted.fetch_add(1, Relaxed);
        let completed = self.completed.clone();
        let released = move || {
            completed.fetch_add(1, Relaxed);
            if let Some(on_released) = on_released {
                on_released(SurfaceReleaseReason::GpuCompleted);
            }
        };
        surfaces::register(
            id,
            texture.source.clone(),
            Some(Box::new(released)),
            Arc::new(move |reason| REGISTRY.fail(generation, reason)),
        );
        Ok(())
    }
    pub fn release_surface(&self, id: ImageId) -> bool {
        surfaces::unregister(id)
    }
    /// Rune couldn't draw a buffer. The next pool the helper offers is refused with the reason,
    /// which makes the shell fall back to software.
    fn fail(&self, generation: u64, reason: String) {
        // Several frames of one pool can fail; the first one speaks for all.
        if self.device_generation() == generation && self.broken().is_none() {
            eprintln!("omasium: Rune couldn't import a page frame: {reason}");
            lock(&self.failures).add(Instant::now(), reason);
            self.lose(generation);
        }
    }
    /// What a lost GPU sets off, for tests.
    pub fn simulate_device_lost_for_test(&self) -> u64 {
        let generation = self.device_generation();
        self.lose(generation);
        generation + 1
    }
    fn lose(&self, generation: u64) {
        if self
            .generation
            .compare_exchange(generation, generation + 1, Relaxed, Relaxed)
            .is_err()
        {
            return;
        }
        let listeners: Vec<_> = lock(&self.lost).iter().filter_map(Weak::upgrade).collect();
        for listener in listeners {
            listener(generation + 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_import_is_tried_again_after_ever_longer() {
        let (mut failures, start) = (Failures::default(), Instant::now());
        let broken =
            |f: &Failures, seconds| f.reason(start + Duration::from_secs(seconds)).is_some();
        assert!(!broken(&failures, 0));
        failures.add(start, "out of memory".into());
        assert!(broken(&failures, 29) && !broken(&failures, 30));
        failures.add(start, "out of memory".into());
        assert!(broken(&failures, 119) && !broken(&failures, 120));
        for _ in 0..40 {
            failures.add(start, "out of memory".into());
        }
        assert!(broken(&failures, 86_400 * 365));
    }

    #[test]
    fn a_dropped_listener_leaves_nothing_behind() {
        let registry = ExternalSurfaceRegistry::default();
        let heard = Arc::new(AtomicU64::new(0));
        for _ in 0..100 {
            let heard = heard.clone();
            drop(registry.on_device_lost(move |_| {
                heard.fetch_add(1, Relaxed);
            }));
        }
        let kept = {
            let heard = heard.clone();
            registry.on_device_lost(move |generation| {
                heard.fetch_add(generation, Relaxed);
            })
        };
        assert_eq!(lock(&registry.lost).len(), 1);
        registry.simulate_device_lost_for_test();
        assert_eq!(heard.load(Relaxed), 1);
        drop(kept);
    }
}
