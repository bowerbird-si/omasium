//! Phase 2.3 independent GPU producer and Phase 2.4 owned-frame resource API.
//!
//! Design invariants:
//! - Fail closed on unsupported hardware, extensions, synchronization, formats,
//!   modifiers, plane counts, device identity, or out-of-bounds layouts.
//! - Never silently fall back to CPU rendering (llvmpipe / SwiftShader) or
//!   linear-layout guesses when a DRM modifier is missing or invalid.
//! - Never retain CEF's borrowed DMA-BUF descriptor past `OnAcceleratedPaint`:
//!   synchronize via Linux `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` -> `VkSemaphore`,
//!   copy on the GPU into an Omasium-owned exportable image, wait for copy
//!   completion, and destroy the temporary source import before returning.

pub mod dmabuf;
pub mod pool;
pub mod signature;
pub mod vulkan;

use std::fmt;
use std::os::fd::{OwnedFd, RawFd};

use serde::{Deserialize, Serialize};

pub use dmabuf::{
    DMA_BUF_SYNC_READ, DMA_BUF_SYNC_WRITE, DRM_FORMAT_MOD_APPLE_GPU_TILED,
    DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR,
    FdSnapshot, I915_FORMAT_MOD_4_TILED, I915_FORMAT_MOD_X_TILED, I915_FORMAT_MOD_Y_TILED,
    modifier_name, open_fd_count, open_fd_snapshot,
};
pub use pool::{SlotPool, SlotPoolStats, SlotState};
pub use signature::{FrameInspection, fnv1a_64, inspect_bgra_frame, render_synthetic_pattern_bgra};
pub use vulkan::{
    ConsumerImportedImage, GpuFrameConsumer, GpuFrameProducer, ModifierSupport,
    SyntheticSourceGenerator, VulkanContext,
};

/// Upper bound on single-frame edge length (16K pixels).
pub const MAX_FRAME_DIM: u32 = 16_384;

/// Maximum DRM DMA-BUF memory planes supported for borrowed source surfaces
/// (Intel CCS, AMD DCC, and multi-plane tiled modifiers).
pub const MAX_DMABUF_PLANES: usize = 4;

/// Supported pixel formats for Phase 2.3/2.4 single-plane GPU frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra8888,
}

impl PixelFormat {
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Bgra8888 => 4,
        }
    }
}

/// Cropped visible rectangle inside a coded GPU surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CropRect {
    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
}

/// Single-plane DMA-BUF description borrowed strictly for the duration of a
/// producer callback (such as CEF's `OnAcceleratedPaint`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorrowedDmaBufPlane {
    pub fd: RawFd,
    pub offset: u64,
    pub stride: u32,
    pub size: u64,
}

/// Borrowed source frame handed to `GpuFrameProducer::copy_from_borrowed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorrowedDmaBufFrame {
    pub format: PixelFormat,
    pub coded_width: u32,
    pub coded_height: u32,
    pub visible_rect: CropRect,
    pub modifier: u64,
    pub plane_count: i32,
    pub plane: BorrowedDmaBufPlane,
    /// Optional auxiliary memory planes (`1..=3`) for multi-plane DRM modifiers
    /// such as Intel CCS or AMD DCC.
    pub extra_planes: [Option<BorrowedDmaBufPlane>; 3],
}

impl BorrowedDmaBufFrame {
    /// Returns the active planes (`1..=plane_count`) as a slice-like `Vec`, or
    /// `None` if `plane_count` is out of range or any required extra plane is missing.
    pub fn planes(&self) -> Option<Vec<BorrowedDmaBufPlane>> {
        if self.plane_count < 1 || self.plane_count > MAX_DMABUF_PLANES as i32 {
            return None;
        }
        let count = self.plane_count as usize;
        let mut out = Vec::with_capacity(count);
        out.push(self.plane);
        for i in 1..count {
            out.push(self.extra_planes[i - 1]?);
        }
        Some(out)
    }
}

/// Validated metadata for an auxiliary DMA-BUF plane (planes `1..=3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedExtraPlane {
    pub offset: u64,
    pub stride: u32,
    pub reported_size: u64,
}

/// Validated single- or multi-plane source layout (pure metadata; no raw fd stored).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedSourceLayout {
    pub format: PixelFormat,
    pub coded_width: u32,
    pub coded_height: u32,
    pub visible_rect: CropRect,
    pub modifier: u64,
    pub plane_count: u32,
    pub offset: u64,
    pub stride: u32,
    pub reported_size: u64,
    pub min_plane_bytes: u64,
    pub extra_planes: Vec<ValidatedExtraPlane>,
}

/// Exact single-plane layout of an Omasium-owned exportable GPU image.
/// Directly matches the parameters required by `wgpu-hal`'s
/// `Device::texture_from_dmabuf_fd` in Phase 2.4.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameLayout {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    pub offset: u64,
    pub stride: u64,
    pub allocation_size: u64,
}

/// Hardware and driver identity for matching producer and consumer devices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDeviceIdentity {
    pub device_name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub device_type: String,
    pub api_version: String,
    pub driver_id: u32,
    pub driver_name: String,
    pub driver_info: String,
    pub device_uuid: [u8; 16],
    pub driver_uuid: [u8; 16],
    pub drm_primary_node: Option<(i64, i64)>,
    pub drm_render_node: Option<(i64, i64)>,
    pub has_queue_family_foreign: bool,
    pub sync_fd_importable: bool,
    pub sync_fd_exportable: bool,
}

/// Serializable descriptor of an allocated Omasium-owned slot (for Phase 2.4
/// pool-allocation IPC over a private Unix socket with `SCM_RIGHTS`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedSlotDescriptor {
    pub pool_generation: u64,
    pub slot_index: usize,
    pub layout: FrameLayout,
    pub device_uuid: [u8; 16],
}

/// Published notification returned by `GpuFrameProducer::copy_from_borrowed`
/// after the GPU copy has finished reading CEF's borrowed image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedFrame {
    pub pool_generation: u64,
    pub slot_index: usize,
    pub sequence: u64,
    pub layout: FrameLayout,
    pub source_modifier: u64,
    pub source_coded_width: u32,
    pub source_coded_height: u32,
    pub source_visible_rect: CropRect,
    pub copy_wait_us: u64,
    pub source_sync_was_pending: bool,
}

/// Omasium-owned exportable frame handoff for Phase 2.4 consumers (e.g. GPUI)
/// or standalone verification consumers.
pub struct OwnedFrameExport {
    pub pool_generation: u64,
    pub slot_index: usize,
    pub sequence: u64,
    pub layout: FrameLayout,
    pub device_uuid: [u8; 16],
    pub dmabuf_fd: OwnedFd,
    pub ready_sync_fd: Option<OwnedFd>,
}

/// Live resource counters for verifying baseline cleanup after runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProducerResourceStats {
    pub pool: SlotPoolStats,
    pub live_temp_source_imports: usize,
    pub live_owned_slot_images: usize,
    pub live_retired_slot_images: usize,
    pub open_fds: Option<usize>,
}

/// Fail-closed error taxonomy for GPU import, synchronization, and ownership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuError {
    LoaderUnavailable(String),
    NoHardwareGpu(String),
    MissingExtension(String),
    UnsupportedSync(String),
    UnsupportedFormat(String),
    UnsupportedModifier {
        modifier: u64,
        reason: String,
    },
    UnsupportedPlaneCount {
        expected: u32,
        actual: i32,
    },
    InvalidLayout(String),
    DeviceMismatch {
        expected_uuid: [u8; 16],
        actual_uuid: [u8; 16],
    },
    PoolExhausted,
    InvalidSlot {
        generation: u64,
        slot_index: usize,
    },
    InvalidSlotState {
        slot_index: usize,
        expected: &'static str,
        actual: String,
    },
    Vulkan {
        op: &'static str,
        code: i32,
    },
    Io(String),
}

impl fmt::Display for GpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LoaderUnavailable(msg) => write!(f, "Vulkan loader unavailable: {msg}"),
            Self::NoHardwareGpu(msg) => write!(f, "no supported hardware Vulkan GPU: {msg}"),
            Self::MissingExtension(ext) => write!(f, "missing required Vulkan extension: {ext}"),
            Self::UnsupportedSync(msg) => write!(f, "unsupported DMA-BUF synchronization: {msg}"),
            Self::UnsupportedFormat(msg) => write!(f, "unsupported pixel format: {msg}"),
            Self::UnsupportedModifier { modifier, reason } => write!(
                f,
                "unsupported DRM modifier {} (0x{modifier:016x}): {reason}",
                modifier_name(*modifier)
            ),
            Self::UnsupportedPlaneCount { expected, actual } => write!(
                f,
                "unsupported plane count: expected {expected}, got {actual}"
            ),
            Self::InvalidLayout(msg) => write!(f, "invalid DMA-BUF layout: {msg}"),
            Self::DeviceMismatch {
                expected_uuid,
                actual_uuid,
            } => write!(
                f,
                "GPU device UUID mismatch: expected {expected_uuid:02x?}, got {actual_uuid:02x?}"
            ),
            Self::PoolExhausted => write!(f, "all Omasium-owned GPU frame slots are busy"),
            Self::InvalidSlot {
                generation,
                slot_index,
            } => write!(
                f,
                "invalid GPU slot (generation={generation}, slot={slot_index})"
            ),
            Self::InvalidSlotState {
                slot_index,
                expected,
                actual,
            } => write!(
                f,
                "invalid slot {slot_index} state: expected {expected}, actual {actual}"
            ),
            Self::Vulkan { op, code } => write!(f, "Vulkan error in {op}: VkResult({code})"),
            Self::Io(msg) => write!(f, "I/O error: {msg}"),
        }
    }
}

impl std::error::Error for GpuError {}

/// Validate a borrowed single- or multi-plane (`1..=4`) DMA-BUF descriptor
/// strictly and fail closed on any unknown, missing, or out-of-bounds field.
pub fn validate_borrowed_layout(
    frame: &BorrowedDmaBufFrame,
) -> Result<ValidatedSourceLayout, GpuError> {
    if frame.plane_count < 1 || frame.plane_count > MAX_DMABUF_PLANES as i32 {
        return Err(GpuError::UnsupportedPlaneCount {
            expected: 1,
            actual: frame.plane_count,
        });
    }
    let plane_count = frame.plane_count as usize;
    let mut validated_extras = Vec::with_capacity(plane_count.saturating_sub(1));
    for idx in 1..plane_count {
        let Some(extra) = frame.extra_planes[idx - 1] else {
            // Report the contiguous number of supplied planes as `expected` so
            // missing auxiliary planes fail closed cleanly.
            return Err(GpuError::UnsupportedPlaneCount {
                expected: idx as u32,
                actual: frame.plane_count,
            });
        };
        if extra.fd < 0 {
            return Err(GpuError::InvalidLayout(format!(
                "plane {idx} fd is invalid ({})",
                extra.fd
            )));
        }
        if extra.stride == 0 {
            return Err(GpuError::InvalidLayout(format!(
                "plane {idx} stride must be non-zero"
            )));
        }
        extra.offset.checked_add(extra.size).ok_or_else(|| {
            GpuError::InvalidLayout(format!("plane {idx} offset + size overflow"))
        })?;
        validated_extras.push(ValidatedExtraPlane {
            offset: extra.offset,
            stride: extra.stride,
            reported_size: extra.size,
        });
    }
    if frame.modifier == DRM_FORMAT_MOD_INVALID {
        return Err(GpuError::UnsupportedModifier {
            modifier: frame.modifier,
            reason: "DRM_FORMAT_MOD_INVALID is forbidden; never guess linear layout".into(),
        });
    }
    if frame.plane.fd < 0 {
        return Err(GpuError::InvalidLayout(format!(
            "plane 0 fd is invalid ({})",
            frame.plane.fd
        )));
    }
    if frame.coded_width == 0
        || frame.coded_height == 0
        || frame.coded_width > MAX_FRAME_DIM
        || frame.coded_height > MAX_FRAME_DIM
    {
        return Err(GpuError::InvalidLayout(format!(
            "invalid coded dimensions {}x{}",
            frame.coded_width, frame.coded_height
        )));
    }
    let vis = frame.visible_rect;
    if vis.width == 0 || vis.height == 0 {
        return Err(GpuError::InvalidLayout(format!(
            "empty visible rect {}x{} at ({}, {})",
            vis.width, vis.height, vis.x, vis.y
        )));
    }
    let vis_right = vis
        .x
        .checked_add(vis.width)
        .ok_or_else(|| GpuError::InvalidLayout("visible rect x+width overflow".into()))?;
    let vis_bottom = vis
        .y
        .checked_add(vis.height)
        .ok_or_else(|| GpuError::InvalidLayout("visible rect y+height overflow".into()))?;
    if vis_right > frame.coded_width || vis_bottom > frame.coded_height {
        return Err(GpuError::InvalidLayout(format!(
            "visible rect ({}, {} + {}x{}) exceeds coded size {}x{}",
            vis.x, vis.y, vis.width, vis.height, frame.coded_width, frame.coded_height
        )));
    }

    let bpp = u64::from(frame.format.bytes_per_pixel());
    let min_row_bytes = u64::from(frame.coded_width)
        .checked_mul(bpp)
        .ok_or_else(|| GpuError::InvalidLayout("row stride overflow".into()))?;
    let stride = u64::from(frame.plane.stride);
    if stride < min_row_bytes {
        return Err(GpuError::InvalidLayout(format!(
            "plane stride {stride} is smaller than minimum row bytes {min_row_bytes} for width {}",
            frame.coded_width
        )));
    }
    let min_plane_bytes = stride
        .checked_mul(u64::from(frame.coded_height))
        .ok_or_else(|| GpuError::InvalidLayout("plane byte size overflow".into()))?;
    frame
        .plane
        .offset
        .checked_add(min_plane_bytes)
        .ok_or_else(|| GpuError::InvalidLayout("plane offset + size overflow".into()))?;
    if frame.plane.size != 0 && frame.plane.size < min_plane_bytes {
        return Err(GpuError::InvalidLayout(format!(
            "reported plane size {} is smaller than stride*height ({min_plane_bytes})",
            frame.plane.size
        )));
    }

    Ok(ValidatedSourceLayout {
        format: frame.format,
        coded_width: frame.coded_width,
        coded_height: frame.coded_height,
        visible_rect: vis,
        modifier: frame.modifier,
        plane_count: frame.plane_count as u32,
        offset: frame.plane.offset,
        stride: frame.plane.stride,
        reported_size: frame.plane.size,
        min_plane_bytes,
        extra_planes: validated_extras,
    })
}
