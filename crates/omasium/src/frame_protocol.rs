//! Narrow, typed producer/consumer protocol for Omasium-owned single-plane GPU
//! frames.
//!
//! Designed so Phase 2.3 (CEF helper producer) and Phase 2.4 (GPUI consumer)
//! integrate over a private Unix `SOCK_SEQPACKET` + `SCM_RIGHTS` frame channel
//! without sharing Vulkan internals or blocking the control socket.

use std::os::fd::OwnedFd;

use serde::{Deserialize, Serialize};

/// Default bounded slot count per active view (`docs/phase-2.md` §2.4).
pub const DEFAULT_SLOT_COUNT: usize = 3;

/// Hard upper bound on slots in one pool to cap GPU memory and fd usage.
pub const MAX_SLOT_COUNT: usize = 4;

/// Maximum number of DRM DMA-BUF memory planes per slot (Intel CCS, AMD DCC,
/// and multi-plane tiled modifiers).
pub const MAX_DMABUF_PLANES: usize = 4;

/// Distinct pool generation namespace for accelerated popup surfaces so
/// `PoolDestroy` and `SlotReleased` never collide with main-page generations.
pub const POPUP_POOL_GEN_OFFSET: u64 = 1 << 48;

/// Invalid DRM format modifier (`DRM_FORMAT_MOD_INVALID`). Never infer linear
/// storage from an invalid or missing modifier.
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Linear DRM format modifier (`DRM_FORMAT_MOD_LINEAR`).
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Apple M-series compressed tiled modifier observed on Asahi Linux (`docs/phase-2.md`).
pub const DRM_FORMAT_MOD_APPLE_TWIDDLED_COMPRESSED: u64 = 0x0c00_0000_0000_0002;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct SessionId(pub u64);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct DocumentId(pub u64);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct GeometryRevision(pub u64);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct PoolGeneration(pub u64);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct SlotIndex(pub u32);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct FrameSequence(pub u64);

/// Distinguishes main page frames from popup widget frames (`docs/phase-2.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SurfaceKind {
    #[default]
    MainPage,
    Popup,
}

/// Supported single-plane pixel format for owned GPU frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    /// Single-plane 8-bit BGRA (`VK_FORMAT_B8G8R8A8_UNORM` / DRM `AR24` / `XR24`).
    Bgra8Unorm,
}

/// Vulkan image layout contract when transferring a slot between producer and
/// GPUI consumer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ImageLayoutContract {
    /// Image rests in `VK_IMAGE_LAYOUT_GENERAL` between producer writes and
    /// consumer sampling (recommended cross-process DMA-BUF contract).
    #[default]
    General,
    /// Image rests in `VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL`.
    ShaderReadOnlyOptimal,
}

/// Physical GPU identity exchanged so cross-device DMA-BUF imports are rejected
/// before touching Vulkan import calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub vendor_id: u32,
    pub device_id: u32,
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
}

/// Single-plane `B8G8R8A8_UNORM` DRM format modifier supported by GPUI's device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModifierCapability {
    pub modifier: u64,
    pub plane_count: u32,
    pub sampled_importable: bool,
    pub max_width: u32,
    pub max_height: u32,
}

/// Capabilities reported by GPUI's wgpu renderer to the producer at startup
/// and after device recovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerCapabilities {
    pub device_name: String,
    pub driver_name: String,
    pub driver_info: String,
    pub backend: String,
    pub is_software_emulated: bool,
    pub max_texture_dimension_2d: u32,
    pub max_slots: u32,
    pub device_identity: Option<DeviceIdentity>,
    pub has_external_memory_fd: bool,
    pub has_external_memory_dma_buf: bool,
    pub has_drm_format_modifier: bool,
    pub has_external_semaphore_fd: bool,
    #[serde(default)]
    pub has_queue_family_foreign: bool,
    pub supported_bgra8_modifiers: Vec<ModifierCapability>,
    pub missing_guarantees: Vec<String>,
}

impl ConsumerCapabilities {
    pub fn supports_dmabuf_import(&self) -> bool {
        !self.is_software_emulated
            && self.has_external_memory_fd
            && self.has_external_memory_dma_buf
            && self.has_drm_format_modifier
            && self.supported_bgra8_modifiers.iter().any(|m| {
                (1..=MAX_DMABUF_PLANES as u32).contains(&m.plane_count) && m.sampled_importable
            })
    }

    pub fn supports_modifier(&self, modifier: u64) -> Option<ModifierCapability> {
        self.supported_bgra8_modifiers.iter().copied().find(|m| {
            m.modifier == modifier
                && (1..=MAX_DMABUF_PLANES as u32).contains(&m.plane_count)
                && m.sampled_importable
        })
    }

    /// Returns a concise human-readable reason why safe DMA-BUF presentation
    /// is unavailable, or `None` if single-plane import is supported.
    pub fn unavailable_reason(&self) -> Option<String> {
        if self.supports_dmabuf_import() {
            return None;
        }
        if self.is_software_emulated {
            return Some(format!(
                "The shell is using software adapter ({}); hardware DMA-BUF presentation unavailable",
                self.device_name
            ));
        }
        if !self.backend.is_empty() && !self.backend.eq_ignore_ascii_case("Vulkan") {
            return Some(format!(
                "The shell is using {} backend ({}) instead of Vulkan; hardware DMA-BUF presentation requires Vulkan",
                self.backend, self.device_name
            ));
        }
        if !self.has_external_memory_fd
            || !self.has_external_memory_dma_buf
            || !self.has_drm_format_modifier
        {
            let mut missing = Vec::new();
            if !self.has_external_memory_fd {
                missing.push("VK_KHR_external_memory_fd");
            }
            if !self.has_external_memory_dma_buf {
                missing.push("VK_EXT_external_memory_dma_buf");
            }
            if !self.has_drm_format_modifier {
                missing.push("VK_EXT_image_drm_format_modifier");
            }
            return Some(format!(
                "The shell's Vulkan device ({}) lacks required DMA-BUF import extensions ({})",
                self.device_name,
                missing.join(", ")
            ));
        }
        Some(format!(
            "The shell's Vulkan device ({}) reports no importable single-plane BGRA8888 DRM modifiers",
            self.device_name
        ))
    }
}

/// Validated metadata for one single-plane BGRA8888 DMA-BUF image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SinglePlaneLayout {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub drm_modifier: u64,
    pub stride: u64,
    pub offset: u64,
    pub size_bytes: u64,
    pub layout: ImageLayoutContract,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutValidationError {
    ZeroDimension,
    ExceedsMaxDimension { width: u32, height: u32, max: u32 },
    InvalidModifier(u64),
    InvalidStride { stride: u64, min_row_bytes: u64 },
    ByteRangeOverflow,
    BufferTooSmall { reported: u64, required: u64 },
    UnsupportedPlaneCount { count: usize, max: usize },
}

impl std::fmt::Display for LayoutValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ZeroDimension => write!(f, "surface width and height must be non-zero"),
            Self::ExceedsMaxDimension { width, height, max } => {
                write!(f, "surface {width}x{height} exceeds max dimension {max}")
            }
            Self::InvalidModifier(m) => {
                write!(f, "rejected invalid/unknown DRM modifier {m:#x}")
            }
            Self::InvalidStride {
                stride,
                min_row_bytes,
            } => write!(f, "stride {stride} smaller than row bytes {min_row_bytes}"),
            Self::ByteRangeOverflow => write!(f, "plane offset + stride * height overflows u64"),
            Self::BufferTooSmall { reported, required } => {
                write!(f, "reported plane size {reported} < required {required}")
            }
            Self::UnsupportedPlaneCount { count, max } => {
                write!(f, "unsupported plane count {count} (must be 1..={max})")
            }
        }
    }
}

impl std::error::Error for LayoutValidationError {}

impl SinglePlaneLayout {
    pub fn validate(&self, max_dimension: u32) -> Result<(), LayoutValidationError> {
        if self.width == 0 || self.height == 0 {
            return Err(LayoutValidationError::ZeroDimension);
        }
        if self.width > max_dimension || self.height > max_dimension {
            return Err(LayoutValidationError::ExceedsMaxDimension {
                width: self.width,
                height: self.height,
                max: max_dimension,
            });
        }
        if self.drm_modifier == DRM_FORMAT_MOD_INVALID {
            return Err(LayoutValidationError::InvalidModifier(self.drm_modifier));
        }
        let min_row_bytes = u64::from(self.width) * 4;
        if self.stride == 0
            || (self.drm_modifier == DRM_FORMAT_MOD_LINEAR && self.stride < min_row_bytes)
        {
            return Err(LayoutValidationError::InvalidStride {
                stride: self.stride,
                min_row_bytes,
            });
        }
        let required = self
            .stride
            .checked_mul(u64::from(self.height))
            .and_then(|bytes| bytes.checked_add(self.offset))
            .ok_or(LayoutValidationError::ByteRangeOverflow)?;
        if self.size_bytes > 0 && self.size_bytes < required {
            return Err(LayoutValidationError::BufferTooSmall {
                reported: self.size_bytes,
                required,
            });
        }
        Ok(())
    }
}

/// Layout metadata for an auxiliary DMA-BUF memory plane (planes `1..=3` for
/// Intel CCS, AMD DCC, and other multi-plane DRM modifiers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraPlaneLayout {
    pub stride: u64,
    pub offset: u64,
    pub size_bytes: u64,
}

impl ExtraPlaneLayout {
    pub fn validate(&self) -> Result<(), LayoutValidationError> {
        if self.stride == 0 {
            return Err(LayoutValidationError::InvalidStride {
                stride: 0,
                min_row_bytes: 1,
            });
        }
        if self.offset.checked_add(self.size_bytes).is_none() {
            return Err(LayoutValidationError::ByteRangeOverflow);
        }
        Ok(())
    }
}

/// Auxiliary DMA-BUF memory plane paired with its transferred file descriptor.
#[derive(Debug)]
pub struct ExtraPlaneFd {
    pub layout: ExtraPlaneLayout,
    pub fd: OwnedFd,
}

/// One Omasium-owned DMA-BUF slot transferred once at pool allocation time.
#[derive(Debug)]
pub struct SlotAllocationDescriptor {
    pub slot: SlotIndex,
    pub plane: SinglePlaneLayout,
    pub fd: OwnedFd,
    /// Optional auxiliary planes (`1..=3`) for multi-plane DRM modifiers.
    pub extra_planes: Vec<ExtraPlaneFd>,
}

impl SlotAllocationDescriptor {
    pub fn plane_count(&self) -> usize {
        1 + self.extra_planes.len()
    }

    pub fn validate(&self, max_dimension: u32) -> Result<(), LayoutValidationError> {
        let total = self.plane_count();
        if total > MAX_DMABUF_PLANES {
            return Err(LayoutValidationError::UnsupportedPlaneCount {
                count: total,
                max: MAX_DMABUF_PLANES,
            });
        }
        self.plane.validate(max_dimension)?;
        for extra in &self.extra_planes {
            extra.layout.validate()?;
        }
        Ok(())
    }
}

/// Allocates a bounded pool of Omasium-owned GPU images for one view geometry.
#[derive(Debug)]
pub struct PoolAllocation {
    pub session: SessionId,
    pub geometry: GeometryRevision,
    pub surface: SurfaceKind,
    pub pool: PoolGeneration,
    pub device: Option<DeviceIdentity>,
    pub slots: Vec<SlotAllocationDescriptor>,
}

/// Producer-to-consumer readiness synchronization contract for one frame.
#[derive(Debug)]
pub enum ProducerSync {
    /// Producer waited for its GPU copy into the owned slot to complete before
    /// publishing (Phase 2.3 first-proof contract).
    ProducerCompleted,
    /// Producer attached a Linux `sync_file` fd (`SCM_RIGHTS`) that signals
    /// when the producer GPU copy finishes.
    SyncFile(OwnedFd),
}

/// Steady-state frame publication referencing an already-allocated slot.
/// Carries zero pixel bytes and zero DMA-BUF descriptors.
#[derive(Debug)]
pub struct FramePublication {
    pub session: SessionId,
    pub document: DocumentId,
    pub geometry: GeometryRevision,
    pub surface: SurfaceKind,
    pub pool: PoolGeneration,
    pub slot: SlotIndex,
    pub sequence: FrameSequence,
    pub width: u32,
    pub height: u32,
    pub sync: ProducerSync,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FreshFrameReason {
    CongestionCleared,
    Revealed,
    DeviceRecovered,
    PoolRebuilt,
    Explicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PoolRebuildReason {
    DeviceLost,
    GeometryChanged,
    ImportFailed,
}

/// Messages sent from the helper producer to the GPUI consumer over the
/// private frame socket.
#[derive(Debug)]
pub enum ProducerMessage {
    PoolAllocate(PoolAllocation),
    FrameReady(FramePublication),
    ProducerCongested {
        session: SessionId,
        document: DocumentId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        pool: PoolGeneration,
        skipped_sequence: FrameSequence,
    },
    PoolDestroy {
        session: SessionId,
        pool: PoolGeneration,
    },
    AcceleratedUnavailable {
        session: SessionId,
        reason: String,
        missing_guarantees: Vec<String>,
    },
}

/// Messages sent from the GPUI consumer back to the helper producer over the
/// private frame socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsumerMessage {
    Capabilities(ConsumerCapabilities),
    SlotReleased {
        session: SessionId,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    },
    RequestFreshFrame {
        session: SessionId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        reason: FreshFrameReason,
    },
    RequestPoolRebuild {
        session: SessionId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        reason: PoolRebuildReason,
    },
    SetThrottled {
        session: SessionId,
        throttled: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_plane_layout_rejects_invalid_modifiers_and_bounds() {
        let valid = SinglePlaneLayout {
            width: 800,
            height: 600,
            format: PixelFormat::Bgra8Unorm,
            drm_modifier: DRM_FORMAT_MOD_APPLE_TWIDDLED_COMPRESSED,
            stride: 3200,
            offset: 0,
            size_bytes: 1_920_000,
            layout: ImageLayoutContract::General,
        };
        assert!(valid.validate(4096).is_ok());

        let invalid_mod = SinglePlaneLayout {
            drm_modifier: DRM_FORMAT_MOD_INVALID,
            ..valid
        };
        assert_eq!(
            invalid_mod.validate(4096),
            Err(LayoutValidationError::InvalidModifier(
                DRM_FORMAT_MOD_INVALID
            ))
        );

        let small_linear_stride = SinglePlaneLayout {
            drm_modifier: DRM_FORMAT_MOD_LINEAR,
            stride: 3199,
            ..valid
        };
        assert!(matches!(
            small_linear_stride.validate(4096),
            Err(LayoutValidationError::InvalidStride { .. })
        ));

        let overflow = SinglePlaneLayout {
            stride: u64::MAX,
            ..valid
        };
        assert_eq!(
            overflow.validate(4096),
            Err(LayoutValidationError::ByteRangeOverflow)
        );

        let too_small = SinglePlaneLayout {
            size_bytes: 1024,
            ..valid
        };
        assert!(matches!(
            too_small.validate(4096),
            Err(LayoutValidationError::BufferTooSmall { .. })
        ));
    }

    #[test]
    fn unavailable_reason_distinguishes_non_vulkan_backend_from_missing_extensions() {
        let base = ConsumerCapabilities {
            device_name: "Apple M1 Pro (G13S C0)".into(),
            driver_name: "Borealis".into(),
            driver_info: String::new(),
            backend: "Gl".into(),
            is_software_emulated: false,
            max_texture_dimension_2d: 16384,
            max_slots: 4,
            device_identity: None,
            has_external_memory_fd: false,
            has_external_memory_dma_buf: false,
            has_drm_format_modifier: false,
            has_external_semaphore_fd: false,
            has_queue_family_foreign: false,
            supported_bgra8_modifiers: Vec::new(),
            missing_guarantees: Vec::new(),
        };
        let gl_reason = base.unavailable_reason().expect("Gl is unsupported");
        assert!(gl_reason.contains("Gl backend"));
        assert!(!gl_reason.contains("lacks required DMA-BUF import extensions"));

        let vk_missing = ConsumerCapabilities {
            backend: "Vulkan".into(),
            has_external_memory_fd: true,
            ..base.clone()
        };
        let vk_reason = vk_missing
            .unavailable_reason()
            .expect("missing Vulkan exts");
        assert!(vk_reason.contains("VK_EXT_external_memory_dma_buf"));
        assert!(vk_reason.contains("VK_EXT_image_drm_format_modifier"));
        assert!(!vk_reason.contains("VK_KHR_external_memory_fd"));

        let multi_plane = ConsumerCapabilities {
            backend: "Vulkan".into(),
            has_external_memory_fd: true,
            has_external_memory_dma_buf: true,
            has_drm_format_modifier: true,
            has_queue_family_foreign: true,
            supported_bgra8_modifiers: vec![ModifierCapability {
                modifier: 0x0100_0000_0000_0004,
                plane_count: 2,
                sampled_importable: true,
                max_width: 16384,
                max_height: 16384,
            }],
            ..base
        };
        assert!(multi_plane.supports_dmabuf_import());
        assert!(
            multi_plane
                .supports_modifier(0x0100_0000_0000_0004)
                .is_some()
        );
        assert!(multi_plane.unavailable_reason().is_none());
    }

    #[test]
    fn extra_plane_layout_rejects_zero_stride_and_overflow() {
        let ok = ExtraPlaneLayout {
            stride: 256,
            offset: 4096,
            size_bytes: 8192,
        };
        assert!(ok.validate().is_ok());

        let zero_stride = ExtraPlaneLayout { stride: 0, ..ok };
        assert!(matches!(
            zero_stride.validate(),
            Err(LayoutValidationError::InvalidStride { .. })
        ));

        let overflow = ExtraPlaneLayout {
            offset: u64::MAX,
            size_bytes: 1,
            ..ok
        };
        assert_eq!(
            overflow.validate(),
            Err(LayoutValidationError::ByteRangeOverflow)
        );
    }
}
