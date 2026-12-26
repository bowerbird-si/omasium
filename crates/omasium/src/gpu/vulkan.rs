//! Vulkan DMA-BUF producer, independent consumer, and synthetic hardware test
//! source built on `ash`.
//!
//! Strictly fails closed:
//! - Rejects software/CPU Vulkan devices (llvmpipe, SwiftShader).
//! - Requires `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf`,
//!   `VK_EXT_image_drm_format_modifier`, and `VK_KHR_external_semaphore_fd`.
//! - Requires `SYNC_FD` external semaphore importability and kernel
//!   `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` support.
//! - Verifies exact format, single-plane DRM modifier, usage, extent, and
//!   device UUID compatibility before importing or exporting any image.

use std::collections::HashMap;
use std::ffi::CStr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ash::{ext, khr, vk};
use serde::{Deserialize, Serialize};

use super::dmabuf::{
    self, DMA_BUF_SYNC_READ, DMA_BUF_SYNC_WRITE, DRM_FORMAT_MOD_APPLE_GPU_TILED,
    DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED, DRM_FORMAT_MOD_LINEAR, I915_FORMAT_MOD_4_TILED,
    I915_FORMAT_MOD_X_TILED, I915_FORMAT_MOD_Y_TILED,
};
use super::pool::SlotPool;
use super::{
    BorrowedDmaBufFrame, BorrowedDmaBufPlane, CropRect, FrameLayout, GpuDeviceIdentity, GpuError,
    MAX_DMABUF_PLANES, OwnedFrameExport, OwnedSlotDescriptor, PixelFormat, ProducerResourceStats,
    PublishedFrame, validate_borrowed_layout,
};

const FENCE_TIMEOUT_NS: u64 = 5_000_000_000; // 5 seconds

use crate::frame_protocol::POPUP_POOL_GEN_OFFSET;

const POPUP_SLOT_CAPACITY: usize = 2;

type CachedFormatProps =
    HashMap<(u64, u32), Option<(vk::Extent3D, vk::ExternalMemoryFeatureFlags)>>;

/// Queried Vulkan capability summary for one DRM format modifier on BGRA8888.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifierSupport {
    pub modifier: u64,
    pub modifier_name: String,
    pub plane_count: u32,
    pub import_transfer_src: bool,
    pub export_and_import_owned: bool,
    pub max_width: u32,
    pub max_height: u32,
}

fn vk_err(op: &'static str, code: vk::Result) -> GpuError {
    GpuError::Vulkan {
        op,
        code: code.as_raw(),
    }
}

fn cstr_to_string(buf: &[std::ffi::c_char]) -> String {
    // SAFETY: Vulkan strings are NUL-terminated fixed-size char arrays.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn device_type_name(ty: vk::PhysicalDeviceType) -> &'static str {
    match ty {
        vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated_gpu",
        vk::PhysicalDeviceType::DISCRETE_GPU => "discrete_gpu",
        vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual_gpu",
        vk::PhysicalDeviceType::CPU => "cpu",
        _ => "other",
    }
}

fn hardware_device_priority(ty: vk::PhysicalDeviceType) -> u8 {
    match ty {
        vk::PhysicalDeviceType::INTEGRATED_GPU => 0,
        vk::PhysicalDeviceType::DISCRETE_GPU => 1,
        vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
        vk::PhysicalDeviceType::OTHER => 3,
        _ => 4,
    }
}

fn memory_plane_aspect(index: usize) -> Option<vk::ImageAspectFlags> {
    match index {
        0 => Some(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT),
        1 => Some(vk::ImageAspectFlags::MEMORY_PLANE_1_EXT),
        2 => Some(vk::ImageAspectFlags::MEMORY_PLANE_2_EXT),
        3 => Some(vk::ImageAspectFlags::MEMORY_PLANE_3_EXT),
        _ => None,
    }
}

fn dmabuf_fd_inode(fd: std::os::fd::RawFd) -> Option<(u64, u64)> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is a valid open descriptor and `stat` is a writable `libc::stat`.
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == 0 {
        // SAFETY: `fstat` returned 0, so `stat` is initialized.
        let st = unsafe { stat.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        return Some((st.st_dev as u64, st.st_ino as u64));
    }
    None
}

struct ImportPlaneInput {
    fd: OwnedFd,
    offset: u64,
    stride: u64,
}

fn owned_modifier_candidates(preferred: u64) -> [u64; 7] {
    [
        preferred,
        DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED,
        DRM_FORMAT_MOD_APPLE_GPU_TILED,
        I915_FORMAT_MOD_4_TILED,
        I915_FORMAT_MOD_Y_TILED,
        I915_FORMAT_MOD_X_TILED,
        DRM_FORMAT_MOD_LINEAR,
    ]
}

/// Owned Vulkan instance + logical device on a verified hardware GPU.
pub struct VulkanContext {
    _entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    queue_family_index: u32,
    queue: vk::Queue,
    external_memory_fd: khr::external_memory_fd::Device,
    external_semaphore_fd: khr::external_semaphore_fd::Device,
    drm_modifier: ext::image_drm_format_modifier::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    identity: GpuDeviceIdentity,
    cached_modifiers: Mutex<Option<Vec<ModifierSupport>>>,
    cached_format_props: Mutex<CachedFormatProps>,
}

impl VulkanContext {
    /// Open a hardware Vulkan device with all DMA-BUF, DRM modifier, and
    /// `SYNC_FD` semaphore capabilities required for Phase 2.3/2.4.
    /// Fails closed if only CPU/software devices exist or required extensions
    /// or sync capabilities are absent.
    pub fn new_hardware(target_device_uuid: Option<[u8; 16]>) -> Result<Self, GpuError> {
        // SAFETY: loads libvulkan.so.1 dynamically via libloading.
        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| GpuError::LoaderUnavailable(e.to_string()))?;

        let app_info = vk::ApplicationInfo::default()
            .application_name(c"omasium-gpu")
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(c"omasium")
            .engine_version(vk::make_api_version(0, 0, 1, 0))
            .api_version(vk::API_VERSION_1_2);
        let instance_info = vk::InstanceCreateInfo::default().application_info(&app_info);

        // SAFETY: `instance_info` has valid lifetime through `create_instance`.
        let instance = unsafe { entry.create_instance(&instance_info, None) }
            .map_err(|e| vk_err("vkCreateInstance", e))?;

        let mut physical_devices =
            unsafe { instance.enumerate_physical_devices() }.map_err(|e| {
                unsafe { instance.destroy_instance(None) };
                vk_err("vkEnumeratePhysicalDevices", e)
            })?;

        if physical_devices.is_empty() {
            unsafe { instance.destroy_instance(None) };
            return Err(GpuError::NoHardwareGpu(
                "Vulkan reported zero physical devices".into(),
            ));
        }

        if target_device_uuid.is_none() {
            physical_devices.sort_by_key(|&pdev| {
                let props = unsafe { instance.get_physical_device_properties(pdev) };
                hardware_device_priority(props.device_type)
            });
        }

        let required_exts = [
            khr::external_memory_fd::NAME,
            ext::external_memory_dma_buf::NAME,
            ext::image_drm_format_modifier::NAME,
            khr::external_semaphore_fd::NAME,
        ];

        let mut rejections = Vec::new();
        for pdev in physical_devices {
            let ext_props = match unsafe { instance.enumerate_device_extension_properties(pdev) } {
                Ok(props) => props,
                Err(e) => {
                    rejections.push(format!("ext query failed: {e:?}"));
                    continue;
                }
            };
            let has_ext = |name: &CStr| {
                ext_props.iter().any(|p| {
                    // SAFETY: Vulkan guarantees NUL-terminated extension names.
                    unsafe { CStr::from_ptr(p.extension_name.as_ptr()) == name }
                })
            };

            let has_drm_props = has_ext(ext::physical_device_drm::NAME);
            let has_queue_family_foreign = has_ext(ext::queue_family_foreign::NAME);

            let mut id_props = vk::PhysicalDeviceIDProperties::default();
            let mut driver_props = vk::PhysicalDeviceDriverProperties::default();
            let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut props2 = vk::PhysicalDeviceProperties2::default()
                .push_next(&mut id_props)
                .push_next(&mut driver_props);
            if has_drm_props {
                props2 = props2.push_next(&mut drm_props);
            }
            // SAFETY: chained structs remain alive across the call.
            unsafe { instance.get_physical_device_properties2(pdev, &mut props2) };

            let base = props2.properties;
            let name = cstr_to_string(&base.device_name);

            // Never allow CPU/software emulation (llvmpipe, SwiftShader) as
            // proof of hardware acceleration.
            if base.device_type == vk::PhysicalDeviceType::CPU {
                rejections.push(format!("{name}: rejected CPU/software device"));
                continue;
            }
            if let Some(expected_uuid) = target_device_uuid
                && id_props.device_uuid != expected_uuid
            {
                rejections.push(format!("{name}: device UUID mismatch"));
                continue;
            }
            if let Some(missing) = required_exts.iter().find(|&&ext| !has_ext(ext)) {
                rejections.push(format!(
                    "{name}: missing extension {}",
                    missing.to_string_lossy()
                ));
                continue;
            }

            // Verify SYNC_FD external semaphore importability (required to wait
            // on Chromium's DMA-BUF implicit sync fence).
            let sem_info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
                .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
            let mut sem_props = vk::ExternalSemaphoreProperties::default();
            unsafe {
                instance.get_physical_device_external_semaphore_properties(
                    pdev,
                    &sem_info,
                    &mut sem_props,
                );
            }
            let sync_fd_importable = sem_props
                .external_semaphore_features
                .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE);
            let sync_fd_exportable = sem_props
                .external_semaphore_features
                .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE);
            if !sync_fd_importable {
                rejections.push(format!("{name}: SYNC_FD semaphore import unsupported"));
                continue;
            }

            // Pick a queue family supporting graphics + transfer (or transfer).
            let queue_families =
                unsafe { instance.get_physical_device_queue_family_properties(pdev) };
            let queue_family_index = queue_families
                .iter()
                .position(|q| {
                    q.queue_count > 0
                        && q.queue_flags
                            .contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::TRANSFER)
                })
                .or_else(|| {
                    queue_families.iter().position(|q| {
                        q.queue_count > 0 && q.queue_flags.contains(vk::QueueFlags::TRANSFER)
                    })
                });
            let Some(queue_family_index) = queue_family_index.map(|i| i as u32) else {
                rejections.push(format!("{name}: no transfer-capable queue family"));
                continue;
            };

            let mut enabled_exts: Vec<*const std::ffi::c_char> =
                required_exts.iter().map(|c| c.as_ptr()).collect();
            if has_queue_family_foreign {
                enabled_exts.push(ext::queue_family_foreign::NAME.as_ptr());
            }
            if has_drm_props {
                enabled_exts.push(ext::physical_device_drm::NAME.as_ptr());
            }

            let priorities = [1.0f32];
            let queue_create = vk::DeviceQueueCreateInfo::default()
                .queue_family_index(queue_family_index)
                .queue_priorities(&priorities);
            let device_info = vk::DeviceCreateInfo::default()
                .queue_create_infos(std::slice::from_ref(&queue_create))
                .enabled_extension_names(&enabled_exts);

            let device = match unsafe { instance.create_device(pdev, &device_info, None) } {
                Ok(dev) => dev,
                Err(e) => {
                    rejections.push(format!("{name}: vkCreateDevice failed ({e:?})"));
                    continue;
                }
            };

            let queue = unsafe { device.get_device_queue(queue_family_index, 0) };
            let external_memory_fd = khr::external_memory_fd::Device::new(&instance, &device);
            let external_semaphore_fd = khr::external_semaphore_fd::Device::new(&instance, &device);
            let drm_modifier = ext::image_drm_format_modifier::Device::new(&instance, &device);
            let memory_properties = unsafe { instance.get_physical_device_memory_properties(pdev) };

            let identity = GpuDeviceIdentity {
                device_name: name,
                vendor_id: base.vendor_id,
                device_id: base.device_id,
                device_type: device_type_name(base.device_type).into(),
                api_version: format!(
                    "{}.{}.{}",
                    vk::api_version_major(base.api_version),
                    vk::api_version_minor(base.api_version),
                    vk::api_version_patch(base.api_version)
                ),
                driver_id: driver_props.driver_id.as_raw() as u32,
                driver_name: cstr_to_string(&driver_props.driver_name),
                driver_info: cstr_to_string(&driver_props.driver_info),
                device_uuid: id_props.device_uuid,
                driver_uuid: id_props.driver_uuid,
                drm_primary_node: (has_drm_props && drm_props.has_primary != 0)
                    .then_some((drm_props.primary_major, drm_props.primary_minor)),
                drm_render_node: (has_drm_props && drm_props.has_render != 0)
                    .then_some((drm_props.render_major, drm_props.render_minor)),
                has_queue_family_foreign,
                sync_fd_importable,
                sync_fd_exportable,
            };

            return Ok(Self {
                _entry: entry,
                instance,
                physical_device: pdev,
                device,
                queue_family_index,
                queue,
                external_memory_fd,
                external_semaphore_fd,
                drm_modifier,
                memory_properties,
                identity,
                cached_modifiers: Mutex::new(None),
                cached_format_props: Mutex::new(HashMap::new()),
            });
        }

        unsafe { instance.destroy_instance(None) };
        Err(GpuError::NoHardwareGpu(rejections.join("; ")))
    }

    pub fn identity(&self) -> &GpuDeviceIdentity {
        &self.identity
    }

    fn external_queue_family(&self) -> u32 {
        if self.identity.has_queue_family_foreign {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else {
            vk::QUEUE_FAMILY_EXTERNAL
        }
    }

    // A failed timed wait does not cancel a submission. Do not let the
    // caller free a temporary import (or return it to CEF) while it is in use.
    fn finish_submission(&self, fence: vk::Fence, operation: &'static str) -> Result<(), GpuError> {
        // SAFETY: this context owns the queue and submitted fence. Submission,
        // waiting and cleanup are serialized by the caller.
        let result = unsafe {
            self.device
                .wait_for_fences(std::slice::from_ref(&fence), true, FENCE_TIMEOUT_NS)
        };
        if let Err(reason) = result {
            if reason != vk::Result::ERROR_DEVICE_LOST {
                // A lost device has already stopped executing these commands.
                // With any other error, wait for the queue before teardown.
                unsafe { self.device.queue_wait_idle(self.queue) }
                    .map_err(|e| vk_err("vkQueueWaitIdle after failed fence wait", e))?;
            }
            return Err(vk_err(operation, reason));
        }
        Ok(())
    }

    fn find_memory_type(&self, type_bits: u32, required: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.memory_properties.memory_type_count).find(|&i| {
            (type_bits & (1u32 << i)) != 0
                && self.memory_properties.memory_types[i as usize]
                    .property_flags
                    .contains(required)
        })
    }

    /// Query every single- or multi-plane (`1..=4`) DRM format modifier
    /// reported by this GPU for `VK_FORMAT_B8G8R8A8_UNORM`, including external
    /// DMA-BUF import/export support.
    ///
    /// Cached per `VulkanContext` because physical-device format properties are
    /// immutable, avoiding repeated Vulkan driver queries on every 120 Hz frame.
    pub fn query_bgra8_modifiers(&self) -> Vec<ModifierSupport> {
        if let Some(cached) = self.cached_modifiers.lock().unwrap().as_ref() {
            return cached.clone();
        }
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fmt_props = vk::FormatProperties2::default().push_next(&mut mod_list);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                vk::Format::B8G8R8A8_UNORM,
                &mut fmt_props,
            );
        }
        let count = mod_list.drm_format_modifier_count as usize;
        if count == 0 {
            *self.cached_modifiers.lock().unwrap() = Some(Vec::new());
            return Vec::new();
        }
        let mut mods = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut mod_list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut mods);
        let mut fmt_props = vk::FormatProperties2::default().push_next(&mut mod_list);
        unsafe {
            self.instance.get_physical_device_format_properties2(
                self.physical_device,
                vk::Format::B8G8R8A8_UNORM,
                &mut fmt_props,
            );
        }

        let mut out = Vec::new();
        for m in mods {
            if m.drm_format_modifier_plane_count == 0
                || m.drm_format_modifier_plane_count > MAX_DMABUF_PLANES as u32
            {
                continue;
            }
            let src_caps = self.query_dmabuf_image_format_props(
                m.drm_format_modifier,
                vk::ImageUsageFlags::TRANSFER_SRC,
            );
            let dst_caps = self.query_dmabuf_image_format_props(
                m.drm_format_modifier,
                vk::ImageUsageFlags::TRANSFER_DST
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC,
            );
            let import_transfer_src = src_caps
                .as_ref()
                .is_some_and(|(_, ext)| ext.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE));
            let export_and_import_owned = dst_caps.as_ref().is_some_and(|(_, ext)| {
                ext.contains(
                    vk::ExternalMemoryFeatureFlags::EXPORTABLE
                        | vk::ExternalMemoryFeatureFlags::IMPORTABLE,
                )
            });
            let (max_width, max_height) = dst_caps
                .or(src_caps)
                .map(|(e, _)| (e.width, e.height))
                .unwrap_or((0, 0));

            out.push(ModifierSupport {
                modifier: m.drm_format_modifier,
                modifier_name: dmabuf::modifier_name(m.drm_format_modifier),
                plane_count: m.drm_format_modifier_plane_count,
                import_transfer_src,
                export_and_import_owned,
                max_width,
                max_height,
            });
        }
        *self.cached_modifiers.lock().unwrap() = Some(out.clone());
        out
    }

    /// Query every single-plane DRM format modifier reported by this GPU for
    /// `VK_FORMAT_B8G8R8A8_UNORM`, including external DMA-BUF import/export support.
    pub fn query_single_plane_modifiers(&self) -> Vec<ModifierSupport> {
        self.query_bgra8_modifiers()
            .into_iter()
            .filter(|m| m.plane_count == 1)
            .collect()
    }

    fn query_dmabuf_image_format_props(
        &self,
        modifier: u64,
        usage: vk::ImageUsageFlags,
    ) -> Option<(vk::Extent3D, vk::ExternalMemoryFeatureFlags)> {
        let key = (modifier, usage.as_raw());
        if let Some(&cached) = self.cached_format_props.lock().unwrap().get(&key) {
            return cached;
        }
        let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(vk::Format::B8G8R8A8_UNORM)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .push_next(&mut ext_info)
            .push_next(&mut mod_info);

        let mut ext_props = vk::ExternalImageFormatProperties::default();
        let mut out_props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);

        let res = unsafe {
            self.instance.get_physical_device_image_format_properties2(
                self.physical_device,
                &info,
                &mut out_props,
            )
        };
        let value = if res.is_err() {
            None
        } else {
            Some((
                out_props.image_format_properties.max_extent,
                ext_props
                    .external_memory_properties
                    .external_memory_features,
            ))
        };
        self.cached_format_props.lock().unwrap().insert(key, value);
        value
    }

    /// Verify exact single- or multi-plane (`1..=4`) modifier compatibility for
    /// a specific usage and extent. Fails closed if unsupported.
    pub fn verify_modifier_planes(
        &self,
        modifier: u64,
        expected_planes: u32,
        usage: vk::ImageUsageFlags,
        required_ext_features: vk::ExternalMemoryFeatureFlags,
        width: u32,
        height: u32,
    ) -> Result<(), GpuError> {
        if expected_planes == 0 || expected_planes > MAX_DMABUF_PLANES as u32 {
            return Err(GpuError::UnsupportedPlaneCount {
                expected: 1,
                actual: expected_planes as i32,
            });
        }
        let supported = self.query_bgra8_modifiers();
        let Some(entry) = supported.iter().find(|m| m.modifier == modifier) else {
            return Err(GpuError::UnsupportedModifier {
                modifier,
                reason: "modifier not reported as a BGRA8888 modifier on this GPU".into(),
            });
        };
        if entry.plane_count != expected_planes {
            return Err(GpuError::UnsupportedPlaneCount {
                expected: entry.plane_count,
                actual: expected_planes as i32,
            });
        }
        let Some((max_extent, ext_features)) =
            self.query_dmabuf_image_format_props(modifier, usage)
        else {
            return Err(GpuError::UnsupportedModifier {
                modifier,
                reason: format!(
                    "vkGetPhysicalDeviceImageFormatProperties2 rejected usage {usage:?}"
                ),
            });
        };
        if !ext_features.contains(required_ext_features) {
            return Err(GpuError::UnsupportedModifier {
                modifier,
                reason: format!(
                    "missing external DMA-BUF features {required_ext_features:?} (got {ext_features:?})"
                ),
            });
        }
        if width > max_extent.width || height > max_extent.height {
            return Err(GpuError::InvalidLayout(format!(
                "extent {}x{} exceeds modifier max {}x{}",
                width, height, max_extent.width, max_extent.height
            )));
        }
        Ok(())
    }

    /// Verify exact single-plane modifier compatibility for a specific usage
    /// and extent. Fails closed if unsupported.
    pub fn verify_single_plane_modifier(
        &self,
        modifier: u64,
        usage: vk::ImageUsageFlags,
        required_ext_features: vk::ExternalMemoryFeatureFlags,
        width: u32,
        height: u32,
    ) -> Result<(), GpuError> {
        self.verify_modifier_planes(modifier, 1, usage, required_ext_features, width, height)
    }

    fn choose_owned_modifier(
        &self,
        preferred: u64,
        width: u32,
        height: u32,
        allowed_modifiers: Option<&[u64]>,
    ) -> Result<u64, GpuError> {
        let usage = vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC;
        let req =
            vk::ExternalMemoryFeatureFlags::EXPORTABLE | vk::ExternalMemoryFeatureFlags::IMPORTABLE;
        let is_allowed =
            |modifier: u64| allowed_modifiers.is_none_or(|list| list.contains(&modifier));

        // Try preferred source modifier first (keeps native GPU tiling/compression),
        // then common single-plane tiled modifiers (Apple, Intel) before linear,
        // then any verified single-plane exportable+importable modifier on this GPU.
        for candidate in owned_modifier_candidates(preferred) {
            if is_allowed(candidate)
                && self
                    .verify_single_plane_modifier(candidate, usage, req, width, height)
                    .is_ok()
            {
                return Ok(candidate);
            }
        }
        for entry in self.query_single_plane_modifiers() {
            if is_allowed(entry.modifier)
                && entry.export_and_import_owned
                && width <= entry.max_width
                && height <= entry.max_height
            {
                return Ok(entry.modifier);
            }
        }
        Err(GpuError::UnsupportedModifier {
            modifier: preferred,
            reason: if allowed_modifiers.is_some() {
                "no single-plane BGRA8888 modifier supported by both producer and consumer".into()
            } else {
                "no exportable+importable single-plane BGRA8888 modifier available".into()
            },
        })
    }

    fn import_dmabuf_image_planes(
        &self,
        planes: Vec<ImportPlaneInput>,
        (width, height): (u32, u32),
        modifier: u64,
        usage: vk::ImageUsageFlags,
    ) -> Result<(vk::Image, Vec<vk::DeviceMemory>), GpuError> {
        let plane_count = planes.len();
        if plane_count == 0 || plane_count > MAX_DMABUF_PLANES {
            return Err(GpuError::UnsupportedPlaneCount {
                expected: 1,
                actual: plane_count as i32,
            });
        }
        if plane_count == 1 {
            let p = planes.into_iter().next().expect("1 plane");
            let (image, memory) = self.import_dmabuf_image(
                p.fd,
                (width, height),
                modifier,
                p.offset,
                p.stride,
                usage,
            )?;
            return Ok((image, vec![memory]));
        }

        let mut fd_sizes = Vec::with_capacity(plane_count);
        for p in &planes {
            fd_sizes.push(dmabuf::dmabuf_byte_size(p.fd.as_fd())?);
        }

        let first_inode = dmabuf_fd_inode(planes[0].fd.as_raw_fd());
        let shared_memory = first_inode.is_some()
            && planes
                .iter()
                .skip(1)
                .all(|p| dmabuf_fd_inode(p.fd.as_raw_fd()) == first_inode);

        let plane_layouts: Vec<vk::SubresourceLayout> = planes
            .iter()
            .map(|p| vk::SubresourceLayout {
                offset: p.offset,
                size: 0,
                row_pitch: p.stride,
                array_pitch: 0,
                depth_pitch: 0,
            })
            .collect();

        let create_flags = if shared_memory {
            vk::ImageCreateFlags::empty()
        } else {
            vk::ImageCreateFlags::DISJOINT
        };
        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&plane_layouts);

        let image_info = vk::ImageCreateInfo::default()
            .flags(create_flags)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_image_info)
            .push_next(&mut mod_explicit);

        let image = unsafe { self.device.create_image(&image_info, None) }
            .map_err(|e| vk_err("vkCreateImage(import_multi_plane)", e))?;

        if shared_memory {
            let mem_reqs = unsafe { self.device.get_image_memory_requirements(image) };
            if fd_sizes[0] < mem_reqs.size {
                unsafe { self.device.destroy_image(image, None) };
                return Err(GpuError::InvalidLayout(format!(
                    "shared multi-plane DMA-BUF allocation size {} is smaller than Vulkan image requirement {}",
                    fd_sizes[0], mem_reqs.size
                )));
            }
            let mut planes_iter = planes.into_iter();
            let plane0 = planes_iter.next().expect("plane 0");
            // Drop remaining dup'd plane fds pointing to the same underlying DMA-BUF.
            drop(planes_iter);

            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            if let Err(e) = unsafe {
                self.external_memory_fd.get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    plane0.fd.as_raw_fd(),
                    &mut fd_props,
                )
            } {
                unsafe { self.device.destroy_image(image, None) };
                return Err(vk_err("vkGetMemoryFdPropertiesKHR(multi_plane)", e));
            }
            let Some(memory_type_index) = self.find_memory_type(
                mem_reqs.memory_type_bits & fd_props.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            ) else {
                unsafe { self.device.destroy_image(image, None) };
                return Err(GpuError::InvalidLayout(
                    "no compatible Vulkan memory type for shared multi-plane DMA-BUF".into(),
                ));
            };

            let raw_fd = plane0.fd.into_raw_fd();
            let mut import_mem = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(raw_fd);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(mem_reqs.size)
                .memory_type_index(memory_type_index)
                .push_next(&mut import_mem)
                .push_next(&mut dedicated);

            let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
                Ok(mem) => mem,
                Err(e) => {
                    unsafe {
                        libc::close(raw_fd);
                        self.device.destroy_image(image, None);
                    }
                    return Err(vk_err("vkAllocateMemory(import_multi_plane)", e));
                }
            };
            if let Err(e) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
                unsafe {
                    self.device.free_memory(memory, None);
                    self.device.destroy_image(image, None);
                }
                return Err(vk_err("vkBindImageMemory(import_multi_plane)", e));
            }
            return Ok((image, vec![memory]));
        }

        // Disjoint multi-plane import: allocate and bind one VkDeviceMemory per plane.
        let mut memories: Vec<vk::DeviceMemory> = Vec::with_capacity(plane_count);
        let cleanup_disjoint = |device: &ash::Device, mems: &[vk::DeviceMemory], img: vk::Image| unsafe {
            for &m in mems {
                device.free_memory(m, None);
            }
            device.destroy_image(img, None);
        };

        for (idx, plane) in planes.into_iter().enumerate() {
            let Some(aspect) = memory_plane_aspect(idx) else {
                cleanup_disjoint(&self.device, &memories, image);
                return Err(GpuError::UnsupportedPlaneCount {
                    expected: MAX_DMABUF_PLANES as u32,
                    actual: (idx + 1) as i32,
                });
            };
            let mut plane_req_info =
                vk::ImagePlaneMemoryRequirementsInfo::default().plane_aspect(aspect);
            let req_info = vk::ImageMemoryRequirementsInfo2::default()
                .image(image)
                .push_next(&mut plane_req_info);
            let mut req_out = vk::MemoryRequirements2::default();
            unsafe {
                self.device
                    .get_image_memory_requirements2(&req_info, &mut req_out);
            }
            let mem_reqs = req_out.memory_requirements;
            if fd_sizes[idx] < mem_reqs.size {
                cleanup_disjoint(&self.device, &memories, image);
                return Err(GpuError::InvalidLayout(format!(
                    "disjoint DMA-BUF plane {idx} size {} is smaller than Vulkan requirement {}",
                    fd_sizes[idx], mem_reqs.size
                )));
            }

            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            if let Err(e) = unsafe {
                self.external_memory_fd.get_memory_fd_properties(
                    vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                    plane.fd.as_raw_fd(),
                    &mut fd_props,
                )
            } {
                cleanup_disjoint(&self.device, &memories, image);
                return Err(vk_err("vkGetMemoryFdPropertiesKHR(disjoint)", e));
            }
            let Some(memory_type_index) = self.find_memory_type(
                mem_reqs.memory_type_bits & fd_props.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            ) else {
                cleanup_disjoint(&self.device, &memories, image);
                return Err(GpuError::InvalidLayout(format!(
                    "no compatible Vulkan memory type for disjoint DMA-BUF plane {idx}"
                )));
            };

            let raw_fd = plane.fd.into_raw_fd();
            let mut import_mem = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(raw_fd);
            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(mem_reqs.size)
                .memory_type_index(memory_type_index)
                .push_next(&mut import_mem);

            let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
                Ok(mem) => mem,
                Err(e) => {
                    unsafe { libc::close(raw_fd) };
                    cleanup_disjoint(&self.device, &memories, image);
                    return Err(vk_err("vkAllocateMemory(disjoint)", e));
                }
            };
            memories.push(memory);
        }

        let mut plane_bind_infos: Vec<vk::BindImagePlaneMemoryInfo<'_>> = (0..plane_count)
            .map(|idx| {
                vk::BindImagePlaneMemoryInfo::default()
                    .plane_aspect(memory_plane_aspect(idx).expect("validated plane index"))
            })
            .collect();
        let bind_infos: Vec<vk::BindImageMemoryInfo<'_>> = memories
            .iter()
            .zip(plane_bind_infos.iter_mut())
            .map(|(&memory, plane_info)| {
                vk::BindImageMemoryInfo::default()
                    .image(image)
                    .memory(memory)
                    .memory_offset(0)
                    .push_next(plane_info)
            })
            .collect();
        if let Err(e) = unsafe { self.device.bind_image_memory2(&bind_infos) } {
            cleanup_disjoint(&self.device, &memories, image);
            return Err(vk_err("vkBindImageMemory2(disjoint)", e));
        }

        Ok((image, memories))
    }

    fn import_dmabuf_image(
        &self,
        dmabuf_fd: OwnedFd,
        (width, height): (u32, u32),
        modifier: u64,
        offset: u64,
        stride: u64,
        usage: vk::ImageUsageFlags,
    ) -> Result<(vk::Image, vk::DeviceMemory), GpuError> {
        let fd_size = dmabuf::dmabuf_byte_size(dmabuf_fd.as_fd())?;

        let plane_layout = vk::SubresourceLayout {
            offset,
            size: 0,
            row_pitch: stride,
            array_pitch: 0,
            depth_pitch: 0,
        };
        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut mod_explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(std::slice::from_ref(&plane_layout));

        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_image_info)
            .push_next(&mut mod_explicit);

        let image = unsafe { self.device.create_image(&image_info, None) }
            .map_err(|e| vk_err("vkCreateImage(import)", e))?;

        let mem_reqs = unsafe { self.device.get_image_memory_requirements(image) };
        if fd_size < mem_reqs.size {
            unsafe { self.device.destroy_image(image, None) };
            return Err(GpuError::InvalidLayout(format!(
                "DMA-BUF allocation size {fd_size} is smaller than Vulkan image requirement {}",
                mem_reqs.size
            )));
        }

        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        if let Err(e) = unsafe {
            self.external_memory_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                dmabuf_fd.as_raw_fd(),
                &mut fd_props,
            )
        } {
            unsafe { self.device.destroy_image(image, None) };
            return Err(vk_err("vkGetMemoryFdPropertiesKHR", e));
        }

        let Some(memory_type_index) = self.find_memory_type(
            mem_reqs.memory_type_bits & fd_props.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        ) else {
            unsafe { self.device.destroy_image(image, None) };
            return Err(GpuError::InvalidLayout(
                "no compatible Vulkan memory type for DMA-BUF fd".into(),
            ));
        };

        // Vulkan takes ownership of the fd ONLY when `vkAllocateMemory` succeeds.
        let raw_fd = dmabuf_fd.into_raw_fd();
        let mut import_mem = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw_fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_reqs.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut import_mem)
            .push_next(&mut dedicated);

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(e) => {
                // SAFETY: `vkAllocateMemory` failed, so Vulkan did not consume `raw_fd`.
                unsafe {
                    libc::close(raw_fd);
                    self.device.destroy_image(image, None);
                }
                return Err(vk_err("vkAllocateMemory(import)", e));
            }
        };

        if let Err(e) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                self.device.free_memory(memory, None);
                self.device.destroy_image(image, None);
            }
            return Err(vk_err("vkBindImageMemory(import)", e));
        }

        Ok((image, memory))
    }

    fn create_exportable_image(
        &self,
        width: u32,
        height: u32,
        modifier: u64,
        usage: vk::ImageUsageFlags,
    ) -> Result<(vk::Image, vk::DeviceMemory, OwnedFd, FrameLayout), GpuError> {
        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mod_slice = [modifier];
        let mut mod_list =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&mod_slice);

        let image_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut ext_image_info)
            .push_next(&mut mod_list);

        let image = unsafe { self.device.create_image(&image_info, None) }
            .map_err(|e| vk_err("vkCreateImage(exportable)", e))?;

        let mut mod_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
        if let Err(e) = unsafe {
            self.drm_modifier
                .get_image_drm_format_modifier_properties(image, &mut mod_props)
        } {
            unsafe { self.device.destroy_image(image, None) };
            return Err(vk_err("vkGetImageDrmFormatModifierPropertiesEXT", e));
        }

        let plane_layout = unsafe {
            self.device.get_image_subresource_layout(
                image,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    mip_level: 0,
                    array_layer: 0,
                },
            )
        };

        let mem_reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let memory_type_index = self
            .find_memory_type(
                mem_reqs.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .or_else(|| {
                self.find_memory_type(mem_reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            });
        let Some(memory_type_index) = memory_type_index else {
            unsafe { self.device.destroy_image(image, None) };
            return Err(GpuError::InvalidLayout(
                "no memory type for exportable image".into(),
            ));
        };

        let mut export_mem = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_reqs.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut export_mem)
            .push_next(&mut dedicated);

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(e) => {
                if std::env::var_os("OMASIUM_GPU_TRACE").is_some() {
                    eprintln!(
                        "omasium-gpu-trace: vkAllocateMemory(exportable) failed: {e:?} extent={width}x{height} mod={modifier:#x} size={} mem_type={memory_type_index} bits={:#x}",
                        mem_reqs.size, mem_reqs.memory_type_bits
                    );
                }
                unsafe { self.device.destroy_image(image, None) };
                return Err(vk_err("vkAllocateMemory(exportable)", e));
            }
        };

        if let Err(e) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                self.device.free_memory(memory, None);
                self.device.destroy_image(image, None);
            }
            return Err(vk_err("vkBindImageMemory(exportable)", e));
        }

        let get_fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let raw_fd = match unsafe { self.external_memory_fd.get_memory_fd(&get_fd_info) } {
            Ok(fd) if fd >= 0 => fd,
            Ok(_) => {
                unsafe {
                    self.device.free_memory(memory, None);
                    self.device.destroy_image(image, None);
                }
                return Err(GpuError::InvalidLayout(
                    "vkGetMemoryFdKHR returned negative fd".into(),
                ));
            }
            Err(e) => {
                unsafe {
                    self.device.free_memory(memory, None);
                    self.device.destroy_image(image, None);
                }
                return Err(vk_err("vkGetMemoryFdKHR", e));
            }
        };
        // SAFETY: `raw_fd` was freshly created by `vkGetMemoryFdKHR`.
        let dmabuf_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let _ = unsafe { libc::fcntl(dmabuf_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };

        let layout = FrameLayout {
            format: PixelFormat::Bgra8888,
            width,
            height,
            modifier: mod_props.drm_format_modifier,
            offset: plane_layout.offset,
            stride: plane_layout.row_pitch,
            allocation_size: mem_reqs.size,
        };

        Ok((image, memory, dmabuf_fd, layout))
    }

    fn create_exportable_sync_semaphore(&self) -> Result<vk::Semaphore, GpuError> {
        let mut export_info = vk::ExportSemaphoreCreateInfo::default()
            .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        let sem_info = vk::SemaphoreCreateInfo::default().push_next(&mut export_info);
        unsafe { self.device.create_semaphore(&sem_info, None) }
            .map_err(|e| vk_err("vkCreateSemaphore(exportable)", e))
    }

    fn import_sync_fd_semaphore(
        &self,
        semaphore: vk::Semaphore,
        sync_fd: OwnedFd,
    ) -> Result<(), GpuError> {
        let raw_fd = sync_fd.into_raw_fd();
        let import_info = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(semaphore)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
            .fd(raw_fd);
        match unsafe { self.external_semaphore_fd.import_semaphore_fd(&import_info) } {
            Ok(()) => Ok(()),
            Err(e) => {
                // SAFETY: `vkImportSemaphoreFdKHR` failed so Vulkan did not consume `raw_fd`.
                unsafe { libc::close(raw_fd) };
                Err(vk_err("vkImportSemaphoreFdKHR", e))
            }
        }
    }

    fn export_sync_fd_semaphore(
        &self,
        semaphore: vk::Semaphore,
    ) -> Result<Option<OwnedFd>, GpuError> {
        let get_info = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(semaphore)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        match unsafe { self.external_semaphore_fd.get_semaphore_fd(&get_info) } {
            Ok(fd) if fd >= 0 => {
                // SAFETY: `fd` is a freshly exported sync_file descriptor.
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                let _ = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
                Ok(Some(owned))
            }
            // Per Vulkan spec for SYNC_FD, -1 indicates an already-signaled semaphore.
            Ok(_) => Ok(None),
            Err(e) => Err(vk_err("vkGetSemaphoreFdKHR", e)),
        }
    }
}

impl Drop for VulkanContext {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

struct OwnedGpuSlot {
    image: vk::Image,
    memory: vk::DeviceMemory,
    dmabuf_fd: OwnedFd,
    layout: FrameLayout,
    ready_sync_fd: Option<OwnedFd>,
}

/// Independent GPU frame producer for the CEF helper process.
///
/// Copies CEF's borrowed DMA-BUF into an Omasium-owned exportable GPU image
/// slot with full source synchronization and GPU completion BEFORE returning
/// CEF's borrowed image.
pub struct GpuFrameProducer {
    slot_capacity: usize,
    pool: SlotPool<OwnedGpuSlot>,
    active_extent: Option<(u32, u32)>,
    popup_pool: SlotPool<OwnedGpuSlot>,
    popup_extent: Option<(u32, u32)>,
    allowed_modifiers: Option<Vec<u64>>,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    copy_fence: vk::Fence,
    source_wait_sem: vk::Semaphore,
    export_ready_sem: Option<vk::Semaphore>,
    live_temp_source_imports: usize,
    live_owned_slot_images: usize,
    live_retired_slot_images: usize,
    // Keep `ctx` last so it drops after explicit cleanup in `Drop`.
    ctx: Arc<VulkanContext>,
}

impl GpuFrameProducer {
    pub fn new(slot_capacity: usize) -> Result<Self, GpuError> {
        Self::new_for_device(slot_capacity, None)
    }

    pub fn new_for_device(
        slot_capacity: usize,
        expected_device_uuid: Option<[u8; 16]>,
    ) -> Result<Self, GpuError> {
        if slot_capacity == 0 {
            return Err(GpuError::InvalidLayout(
                "slot_capacity must be at least 1".into(),
            ));
        }
        let ctx = Arc::new(VulkanContext::new_hardware(expected_device_uuid)?);
        if let Some(expected_uuid) = expected_device_uuid
            && ctx.identity().device_uuid != expected_uuid
        {
            return Err(GpuError::DeviceMismatch {
                expected_uuid,
                actual_uuid: ctx.identity().device_uuid,
            });
        }
        Self::new_with_shared_context(slot_capacity, ctx)
    }

    /// Creates a per-view GPU frame producer that reuses a shared, long-lived
    /// [`VulkanContext`] (logical device, queue, and cached modifier/format
    /// queries) while keeping its own slot pool, command pool, fences, and
    /// semaphores so hiding a tab frees all per-tab VRAM immediately without
    /// recreating the Vulkan device.
    pub fn new_with_shared_context(
        slot_capacity: usize,
        ctx: Arc<VulkanContext>,
    ) -> Result<Self, GpuError> {
        if slot_capacity == 0 {
            return Err(GpuError::InvalidLayout(
                "slot_capacity must be at least 1".into(),
            ));
        }
        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(ctx.queue_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let command_pool = unsafe { ctx.device.create_command_pool(&pool_info, None) }
            .map_err(|e| vk_err("vkCreateCommandPool", e))?;

        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffer = match unsafe { ctx.device.allocate_command_buffers(&alloc_info) } {
            Ok(bufs) => bufs[0],
            Err(e) => {
                unsafe { ctx.device.destroy_command_pool(command_pool, None) };
                return Err(vk_err("vkAllocateCommandBuffers", e));
            }
        };

        let fence_info = vk::FenceCreateInfo::default();
        let copy_fence = match unsafe { ctx.device.create_fence(&fence_info, None) } {
            Ok(f) => f,
            Err(e) => {
                unsafe { ctx.device.destroy_command_pool(command_pool, None) };
                return Err(vk_err("vkCreateFence", e));
            }
        };

        let sem_info = vk::SemaphoreCreateInfo::default();
        let source_wait_sem = match unsafe { ctx.device.create_semaphore(&sem_info, None) } {
            Ok(s) => s,
            Err(e) => {
                unsafe {
                    ctx.device.destroy_fence(copy_fence, None);
                    ctx.device.destroy_command_pool(command_pool, None);
                }
                return Err(vk_err("vkCreateSemaphore(source_wait)", e));
            }
        };

        let export_ready_sem = if ctx.identity().sync_fd_exportable {
            match ctx.create_exportable_sync_semaphore() {
                Ok(s) => Some(s),
                Err(e) => {
                    unsafe {
                        ctx.device.destroy_semaphore(source_wait_sem, None);
                        ctx.device.destroy_fence(copy_fence, None);
                        ctx.device.destroy_command_pool(command_pool, None);
                    }
                    return Err(e);
                }
            }
        } else {
            None
        };

        Ok(Self {
            slot_capacity,
            pool: SlotPool::new(0, Vec::new()),
            active_extent: None,
            popup_pool: SlotPool::new(POPUP_POOL_GEN_OFFSET, Vec::new()),
            popup_extent: None,
            allowed_modifiers: None,
            command_pool,
            command_buffer,
            copy_fence,
            source_wait_sem,
            export_ready_sem,
            live_temp_source_imports: 0,
            live_owned_slot_images: 0,
            live_retired_slot_images: 0,
            ctx,
        })
    }

    pub fn set_allowed_modifiers(&mut self, modifiers: Vec<u64>) {
        self.allowed_modifiers = Some(modifiers);
    }

    pub fn pool_generation(&self) -> u64 {
        self.pool.generation()
    }

    /// Force a fresh pool generation to be allocated on the next frame copy
    /// (e.g. after consumer device loss, geometry revision change, or import failure).
    pub fn force_reallocate_pool(&mut self) {
        self.active_extent = None;
    }

    /// Duplicate all active owned slot DMA-BUF descriptors once at pool
    /// allocation time for `SCM_RIGHTS` transfer over the private frame channel.
    pub fn export_active_pool(
        &self,
    ) -> Result<(u64, Vec<(OwnedSlotDescriptor, OwnedFd)>), GpuError> {
        let generation = self.pool.generation();
        if generation == 0 || self.pool.capacity() == 0 {
            return Err(GpuError::InvalidLayout("no active GPU slot pool".into()));
        }
        let uuid = self.ctx.identity().device_uuid;
        let mut exported = Vec::with_capacity(self.pool.capacity());
        for idx in 0..self.pool.capacity() {
            let slot = self.pool.resource(idx).ok_or(GpuError::InvalidSlot {
                generation,
                slot_index: idx,
            })?;
            let fd = dmabuf::dup_fd_cloexec(slot.dmabuf_fd.as_raw_fd())?;
            exported.push((
                OwnedSlotDescriptor {
                    pool_generation: generation,
                    slot_index: idx,
                    layout: slot.layout,
                    device_uuid: uuid,
                },
                fd,
            ));
        }
        Ok((generation, exported))
    }

    pub fn device_identity(&self) -> &GpuDeviceIdentity {
        self.ctx.identity()
    }

    pub fn query_single_plane_modifiers(&self) -> Vec<ModifierSupport> {
        self.ctx.query_single_plane_modifiers()
    }

    pub fn resource_stats(&self) -> ProducerResourceStats {
        ProducerResourceStats {
            pool: self.pool.stats(),
            live_temp_source_imports: self.live_temp_source_imports,
            live_owned_slot_images: self.live_owned_slot_images,
            live_retired_slot_images: self.live_retired_slot_images,
            open_fds: dmabuf::open_fd_count().ok(),
        }
    }

    /// Describe all active owned slots (for Phase 2.4 allocation-time handoff).
    pub fn active_slot_descriptors(&self) -> Vec<OwnedSlotDescriptor> {
        let generation = self.pool.generation();
        let uuid = self.ctx.identity().device_uuid;
        (0..self.pool.capacity())
            .filter_map(|idx| {
                self.pool.resource(idx).map(|slot| OwnedSlotDescriptor {
                    pool_generation: generation,
                    slot_index: idx,
                    layout: slot.layout,
                    device_uuid: uuid,
                })
            })
            .collect()
    }

    fn destroy_slot(&mut self, slot: OwnedGpuSlot, retired: bool) {
        unsafe {
            self.ctx.device.destroy_image(slot.image, None);
            self.ctx.device.free_memory(slot.memory, None);
        }
        drop(slot.dmabuf_fd);
        drop(slot.ready_sync_fd);
        if retired {
            self.live_retired_slot_images = self.live_retired_slot_images.saturating_sub(1);
        } else {
            self.live_owned_slot_images = self.live_owned_slot_images.saturating_sub(1);
        }
    }

    /// Immediately retire and destroy all idle (`Free`/`Ready`) slots in the
    /// active pool while preserving any `InUse` slots in `retired_in_use`.
    /// Call on resize so old DMA-BUFs are released before Chromium finishes
    /// rasterizing the resized viewport.
    pub fn retire_idle_slots(&mut self) {
        let old_active = self.live_owned_slot_images;
        let idle_old = self.pool.retire_active();
        let moved_to_retired = old_active.saturating_sub(idle_old.len());
        self.live_retired_slot_images += moved_to_retired;
        self.live_owned_slot_images = 0;
        self.active_extent = None;
        for slot in idle_old {
            unsafe {
                self.ctx.device.destroy_image(slot.image, None);
                self.ctx.device.free_memory(slot.memory, None);
            }
            drop(slot.dmabuf_fd);
            drop(slot.ready_sync_fd);
        }
    }

    fn ensure_pool_for(
        &mut self,
        width: u32,
        height: u32,
        preferred_modifier: u64,
    ) -> Result<(), GpuError> {
        // High-DPI / Retina surfaces (>= 3.5M physical pixels, e.g. 3452×2146 @ 2× ≈ 28.3 MiB/slot)
        // cap pools at 2 slots so unified-memory Vulkan drivers (e.g. Asahi honeykrisp) avoid OOM
        // both at initial creation and after resizing from a small window to fullscreen.
        let high_res = u64::from(width).saturating_mul(u64::from(height)) >= 3_500_000;
        let target_slots = if high_res {
            self.slot_capacity.min(2)
        } else {
            self.slot_capacity
        };
        if self.active_extent == Some((width, height))
            && self.pool.capacity() >= 1
            && self.pool.capacity() <= target_slots
        {
            return Ok(());
        }

        let owned_modifier = self.ctx.choose_owned_modifier(
            preferred_modifier,
            width,
            height,
            self.allowed_modifiers.as_deref(),
        )?;
        let usage = vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC;

        // Free idle slots from the previous pool BEFORE allocating the new
        // pool so resizes never double peak GPU memory.
        self.retire_idle_slots();

        let min_viable_slots = target_slots.min(2);
        let mut new_slots = Vec::with_capacity(target_slots);
        for slot_idx in 0..target_slots {
            match self
                .ctx
                .create_exportable_image(width, height, owned_modifier, usage)
            {
                Ok((image, memory, dmabuf_fd, layout)) => {
                    new_slots.push(OwnedGpuSlot {
                        image,
                        memory,
                        dmabuf_fd,
                        layout,
                        ready_sync_fd: None,
                    });
                }
                Err(GpuError::Vulkan { code, .. })
                    if (code == vk::Result::ERROR_OUT_OF_DEVICE_MEMORY.as_raw()
                        || code == vk::Result::ERROR_OUT_OF_HOST_MEMORY.as_raw())
                        && new_slots.len() >= min_viable_slots =>
                {
                    eprintln!(
                        "omasium: GPU pool stepped down from {target_slots} to {} slots for {width}×{height} (slot {slot_idx} hit VkResult({code}))",
                        new_slots.len()
                    );
                    break;
                }
                Err(e) => {
                    for s in new_slots {
                        unsafe {
                            self.ctx.device.destroy_image(s.image, None);
                            self.ctx.device.free_memory(s.memory, None);
                        }
                    }
                    return Err(e);
                }
            }
        }

        let allocated = new_slots.len();
        let to_destroy = self.pool.reallocate(new_slots);
        self.live_owned_slot_images = allocated;
        for slot in to_destroy {
            unsafe {
                self.ctx.device.destroy_image(slot.image, None);
                self.ctx.device.free_memory(slot.memory, None);
            }
            drop(slot.dmabuf_fd);
            drop(slot.ready_sync_fd);
        }
        self.active_extent = Some((width, height));
        Ok(())
    }

    /// Borrow CEF's DMA-BUF strictly inside `OnAcceleratedPaint`:
    /// 1. Validate exact single- or multi-plane (`1..=4`) layout, modifier, crop, and bounds.
    /// 2. Export source readiness `sync_file` via `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`.
    /// 3. Temporarily import duplicated source plane fds onto the GPU.
    /// 4. GPU-copy `visible_rect` into a free Omasium-owned exportable slot,
    ///    waiting on the source `sync_file` semaphore.
    /// 5. Wait for GPU copy completion (`vkWaitForFences`) BEFORE returning.
    /// 6. Destroy the temporary source `VkImage` and all `VkDeviceMemory` BEFORE returning.
    pub fn copy_from_borrowed(
        &mut self,
        source: &BorrowedDmaBufFrame,
    ) -> Result<PublishedFrame, GpuError> {
        let validated = validate_borrowed_layout(source)?;
        let source_planes = source.planes().ok_or(GpuError::UnsupportedPlaneCount {
            expected: 1,
            actual: source.plane_count,
        })?;

        // SAFETY: `source.plane.fd` is validated non-negative and borrowed for
        // the duration of this call.
        let borrowed_fd = unsafe { BorrowedFd::borrow_raw(source.plane.fd) };

        // Check actual kernel DMA-BUF byte size against declared layout on every plane.
        let fd_size = dmabuf::dmabuf_byte_size(borrowed_fd)?;
        let required_end = validated
            .offset
            .checked_add(validated.min_plane_bytes.max(validated.reported_size))
            .ok_or_else(|| GpuError::InvalidLayout("plane byte range overflow".into()))?;
        if fd_size < required_end {
            return Err(GpuError::InvalidLayout(format!(
                "DMA-BUF size {fd_size} is smaller than required offset+plane span {required_end}"
            )));
        }
        for (idx, extra) in source_planes.iter().enumerate().skip(1) {
            // SAFETY: extra plane fd was validated non-negative by `validate_borrowed_layout`.
            let extra_borrowed = unsafe { BorrowedFd::borrow_raw(extra.fd) };
            let extra_fd_size = dmabuf::dmabuf_byte_size(extra_borrowed)?;
            let extra_end = extra.offset.checked_add(extra.size).ok_or_else(|| {
                GpuError::InvalidLayout(format!("plane {idx} byte range overflow"))
            })?;
            if extra_fd_size < extra_end {
                return Err(GpuError::InvalidLayout(format!(
                    "DMA-BUF plane {idx} size {extra_fd_size} is smaller than offset+size {extra_end}"
                )));
            }
        }

        // Establish producer readiness via Linux DMA-BUF sync_file contract.
        // Fails closed if the descriptor is not a DMA-BUF or sync export fails.
        let source_sync_fd = dmabuf::export_sync_file(borrowed_fd, DMA_BUF_SYNC_READ)?;
        let source_sync_was_pending = !dmabuf::sync_file_is_signaled(source_sync_fd.as_fd())
            .map_err(|e| GpuError::UnsupportedSync(format!("sync_file poll failed: {e}")))?;

        // Verify exact source modifier + plane count + TRANSFER_SRC + IMPORTABLE.
        self.ctx.verify_modifier_planes(
            validated.modifier,
            validated.plane_count,
            vk::ImageUsageFlags::TRANSFER_SRC,
            vk::ExternalMemoryFeatureFlags::IMPORTABLE,
            validated.coded_width,
            validated.coded_height,
        )?;

        // Ensure owned exportable slot pool exists for the cropped visible extent.
        let vis = validated.visible_rect;
        self.ensure_pool_for(vis.width, vis.height, validated.modifier)?;

        // Select a free (or superseded unacquired ready) slot. Never touches InUse.
        let (generation, slot_index, sequence) = self.pool.begin_copy()?;

        // Duplicate source plane fds strictly for temporary Vulkan import inside this call.
        let mut import_planes = Vec::with_capacity(source_planes.len());
        for p in &source_planes {
            match dmabuf::dup_fd_cloexec(p.fd) {
                Ok(fd) => import_planes.push(ImportPlaneInput {
                    fd,
                    offset: p.offset,
                    stride: u64::from(p.stride),
                }),
                Err(e) => {
                    self.pool.abort_copy(slot_index);
                    return Err(e);
                }
            }
        }

        let (src_image, src_memories) = match self.ctx.import_dmabuf_image_planes(
            import_planes,
            (validated.coded_width, validated.coded_height),
            validated.modifier,
            vk::ImageUsageFlags::TRANSFER_SRC,
        ) {
            Ok(pair) => {
                self.live_temp_source_imports += 1;
                pair
            }
            Err(e) => {
                self.pool.abort_copy(slot_index);
                return Err(e);
            }
        };

        // Run the GPU copy + fence wait; always destroy temporary source import
        // BEFORE returning regardless of success or error.
        let copy_result = self.execute_gpu_copy(src_image, source_sync_fd, slot_index, vis, false);

        // Destroy temporary source import BEFORE returning from callback!
        unsafe {
            self.ctx.device.destroy_image(src_image, None);
            for mem in src_memories {
                self.ctx.device.free_memory(mem, None);
            }
        }
        self.live_temp_source_imports = self.live_temp_source_imports.saturating_sub(1);

        let (copy_wait_us, ready_sync_fd, layout) = match copy_result {
            Ok(res) => res,
            Err(e) => {
                self.pool.abort_copy(slot_index);
                return Err(e);
            }
        };

        if let Some(slot) = self.pool.resource_mut(slot_index) {
            slot.ready_sync_fd = ready_sync_fd;
        }
        self.pool.finish_copy(slot_index, sequence)?;

        Ok(PublishedFrame {
            pool_generation: generation,
            slot_index,
            sequence,
            layout,
            source_modifier: validated.modifier,
            source_coded_width: validated.coded_width,
            source_coded_height: validated.coded_height,
            source_visible_rect: vis,
            copy_wait_us,
            source_sync_was_pending,
        })
    }

    pub fn popup_pool_generation(&self) -> u64 {
        self.popup_pool.generation()
    }

    pub fn force_reallocate_popup_pool(&mut self) {
        self.popup_extent = None;
    }

    fn ensure_popup_pool_for(
        &mut self,
        width: u32,
        height: u32,
        preferred_modifier: u64,
    ) -> Result<(), GpuError> {
        if self.popup_extent == Some((width, height))
            && self.popup_pool.capacity() == POPUP_SLOT_CAPACITY
        {
            return Ok(());
        }

        let owned_modifier = self.ctx.choose_owned_modifier(
            preferred_modifier,
            width,
            height,
            self.allowed_modifiers.as_deref(),
        )?;
        let usage = vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC;

        let idle_old = self.popup_pool.retire_active();
        self.popup_extent = None;
        for slot in idle_old {
            unsafe {
                self.ctx.device.destroy_image(slot.image, None);
                self.ctx.device.free_memory(slot.memory, None);
            }
            drop(slot.dmabuf_fd);
            drop(slot.ready_sync_fd);
        }

        let mut new_slots = Vec::with_capacity(POPUP_SLOT_CAPACITY);
        for _ in 0..POPUP_SLOT_CAPACITY {
            match self
                .ctx
                .create_exportable_image(width, height, owned_modifier, usage)
            {
                Ok((image, memory, dmabuf_fd, layout)) => {
                    new_slots.push(OwnedGpuSlot {
                        image,
                        memory,
                        dmabuf_fd,
                        layout,
                        ready_sync_fd: None,
                    });
                }
                Err(e) => {
                    for s in new_slots {
                        unsafe {
                            self.ctx.device.destroy_image(s.image, None);
                            self.ctx.device.free_memory(s.memory, None);
                        }
                    }
                    return Err(e);
                }
            }
        }

        let to_destroy = self.popup_pool.reallocate(new_slots);
        for slot in to_destroy {
            unsafe {
                self.ctx.device.destroy_image(slot.image, None);
                self.ctx.device.free_memory(slot.memory, None);
            }
            drop(slot.dmabuf_fd);
            drop(slot.ready_sync_fd);
        }
        self.popup_extent = Some((width, height));
        Ok(())
    }

    /// Borrow a CEF popup DMA-BUF strictly inside `OnAcceleratedPaint(POPUP)`
    /// and GPU-copy it into the lazy popup pool with full sync and completion.
    pub fn copy_popup_from_borrowed(
        &mut self,
        source: &BorrowedDmaBufFrame,
    ) -> Result<PublishedFrame, GpuError> {
        let validated = validate_borrowed_layout(source)?;
        let source_planes = source.planes().ok_or(GpuError::UnsupportedPlaneCount {
            expected: 1,
            actual: source.plane_count,
        })?;
        // SAFETY: `source.plane.fd` is validated non-negative and borrowed for
        // the duration of this call.
        let borrowed_fd = unsafe { BorrowedFd::borrow_raw(source.plane.fd) };
        let fd_size = dmabuf::dmabuf_byte_size(borrowed_fd)?;
        let required_end = validated
            .offset
            .checked_add(validated.min_plane_bytes.max(validated.reported_size))
            .ok_or_else(|| GpuError::InvalidLayout("plane byte range overflow".into()))?;
        if fd_size < required_end {
            return Err(GpuError::InvalidLayout(format!(
                "DMA-BUF size {fd_size} is smaller than required offset+plane span {required_end}"
            )));
        }
        for (idx, extra) in source_planes.iter().enumerate().skip(1) {
            let extra_borrowed = unsafe { BorrowedFd::borrow_raw(extra.fd) };
            let extra_fd_size = dmabuf::dmabuf_byte_size(extra_borrowed)?;
            let extra_end = extra.offset.checked_add(extra.size).ok_or_else(|| {
                GpuError::InvalidLayout(format!("plane {idx} byte range overflow"))
            })?;
            if extra_fd_size < extra_end {
                return Err(GpuError::InvalidLayout(format!(
                    "DMA-BUF plane {idx} size {extra_fd_size} is smaller than offset+size {extra_end}"
                )));
            }
        }

        let source_sync_fd = dmabuf::export_sync_file(borrowed_fd, DMA_BUF_SYNC_READ)?;
        let source_sync_was_pending = !dmabuf::sync_file_is_signaled(source_sync_fd.as_fd())
            .map_err(|e| GpuError::UnsupportedSync(format!("sync_file poll failed: {e}")))?;

        self.ctx.verify_modifier_planes(
            validated.modifier,
            validated.plane_count,
            vk::ImageUsageFlags::TRANSFER_SRC,
            vk::ExternalMemoryFeatureFlags::IMPORTABLE,
            validated.coded_width,
            validated.coded_height,
        )?;

        let vis = validated.visible_rect;
        self.ensure_popup_pool_for(vis.width, vis.height, validated.modifier)?;
        let (generation, slot_index, sequence) = self.popup_pool.begin_copy()?;

        let mut import_planes = Vec::with_capacity(source_planes.len());
        for p in &source_planes {
            match dmabuf::dup_fd_cloexec(p.fd) {
                Ok(fd) => import_planes.push(ImportPlaneInput {
                    fd,
                    offset: p.offset,
                    stride: u64::from(p.stride),
                }),
                Err(e) => {
                    self.popup_pool.abort_copy(slot_index);
                    return Err(e);
                }
            }
        }

        let (src_image, src_memories) = match self.ctx.import_dmabuf_image_planes(
            import_planes,
            (validated.coded_width, validated.coded_height),
            validated.modifier,
            vk::ImageUsageFlags::TRANSFER_SRC,
        ) {
            Ok(pair) => {
                self.live_temp_source_imports += 1;
                pair
            }
            Err(e) => {
                self.popup_pool.abort_copy(slot_index);
                return Err(e);
            }
        };

        let copy_result = self.execute_gpu_copy(src_image, source_sync_fd, slot_index, vis, true);

        unsafe {
            self.ctx.device.destroy_image(src_image, None);
            for mem in src_memories {
                self.ctx.device.free_memory(mem, None);
            }
        }
        self.live_temp_source_imports = self.live_temp_source_imports.saturating_sub(1);

        let (copy_wait_us, ready_sync_fd, layout) = match copy_result {
            Ok(res) => res,
            Err(e) => {
                self.popup_pool.abort_copy(slot_index);
                return Err(e);
            }
        };

        if let Some(slot) = self.popup_pool.resource_mut(slot_index) {
            slot.ready_sync_fd = ready_sync_fd;
        }
        self.popup_pool.finish_copy(slot_index, sequence)?;

        Ok(PublishedFrame {
            pool_generation: generation,
            slot_index,
            sequence,
            layout,
            source_modifier: validated.modifier,
            source_coded_width: validated.coded_width,
            source_coded_height: validated.coded_height,
            source_visible_rect: vis,
            copy_wait_us,
            source_sync_was_pending,
        })
    }

    pub fn export_active_popup_pool(
        &self,
    ) -> Result<(u64, Vec<(OwnedSlotDescriptor, OwnedFd)>), GpuError> {
        let generation = self.popup_pool.generation();
        if generation <= POPUP_POOL_GEN_OFFSET || self.popup_pool.capacity() == 0 {
            return Err(GpuError::InvalidLayout(
                "no active GPU popup slot pool".into(),
            ));
        }
        let uuid = self.ctx.identity().device_uuid;
        let mut exported = Vec::with_capacity(self.popup_pool.capacity());
        for idx in 0..self.popup_pool.capacity() {
            let slot = self.popup_pool.resource(idx).ok_or(GpuError::InvalidSlot {
                generation,
                slot_index: idx,
            })?;
            let fd = dmabuf::dup_fd_cloexec(slot.dmabuf_fd.as_raw_fd())?;
            exported.push((
                OwnedSlotDescriptor {
                    pool_generation: generation,
                    slot_index: idx,
                    layout: slot.layout,
                    device_uuid: uuid,
                },
                fd,
            ));
        }
        Ok((generation, exported))
    }

    pub fn mark_popup_slot_in_use(
        &mut self,
        generation: u64,
        slot_index: usize,
    ) -> Result<(u64, Option<OwnedFd>), GpuError> {
        let sequence = self.popup_pool.acquire_slot(generation, slot_index)?;
        let slot = self
            .popup_pool
            .resource_mut(slot_index)
            .ok_or(GpuError::InvalidSlot {
                generation,
                slot_index,
            })?;
        let ready_sync_fd = slot.ready_sync_fd.take();
        Ok((sequence, ready_sync_fd))
    }

    pub fn release_popup_slot(
        &mut self,
        generation: u64,
        slot_index: usize,
    ) -> Result<(), GpuError> {
        if let Some(retired_slot) = self.popup_pool.release(generation, slot_index)? {
            unsafe {
                self.ctx.device.destroy_image(retired_slot.image, None);
                self.ctx.device.free_memory(retired_slot.memory, None);
            }
            drop(retired_slot.dmabuf_fd);
            drop(retired_slot.ready_sync_fd);
        } else if let Some(slot) = self.popup_pool.resource_mut(slot_index) {
            slot.ready_sync_fd = None;
        }
        Ok(())
    }

    pub fn release_all_popup_slots(&mut self) {
        let slots = self.popup_pool.drain_all();
        for slot in slots {
            unsafe {
                self.ctx.device.destroy_image(slot.image, None);
                self.ctx.device.free_memory(slot.memory, None);
            }
            drop(slot.dmabuf_fd);
            drop(slot.ready_sync_fd);
        }
        self.popup_extent = None;
    }

    fn execute_gpu_copy(
        &mut self,
        src_image: vk::Image,
        source_sync_fd: OwnedFd,
        slot_index: usize,
        vis: CropRect,
        is_popup: bool,
    ) -> Result<(u64, Option<OwnedFd>, FrameLayout), GpuError> {
        let pool = if is_popup {
            &self.popup_pool
        } else {
            &self.pool
        };
        let (dst_image, dst_layout) = {
            let slot = pool.resource(slot_index).ok_or(GpuError::InvalidSlot {
                generation: pool.generation(),
                slot_index,
            })?;
            (slot.image, slot.layout)
        };

        self.ctx
            .import_sync_fd_semaphore(self.source_wait_sem, source_sync_fd)?;

        unsafe {
            self.ctx
                .device
                .reset_fences(std::slice::from_ref(&self.copy_fence))
                .map_err(|e| vk_err("vkResetFences", e))?;
            self.ctx
                .device
                .reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                .map_err(|e| vk_err("vkResetCommandBuffer", e))?;

            let begin_info = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.ctx
                .device
                .begin_command_buffer(self.command_buffer, &begin_info)
                .map_err(|e| vk_err("vkBeginCommandBuffer", e))?;

            let subresource = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let ext_qf = self.ctx.external_queue_family();
            let our_qf = self.ctx.queue_family_index;

            // Acquire source from external/foreign producer preserving compressed
            // contents (`GENERAL -> TRANSFER_SRC_OPTIMAL`), and prepare destination.
            let pre_barriers = [
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(ext_qf)
                    .dst_queue_family_index(our_qf)
                    .image(src_image)
                    .subresource_range(subresource),
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(dst_image)
                    .subresource_range(subresource),
            ];
            self.ctx.device.cmd_pipeline_barrier(
                self.command_buffer,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &pre_barriers,
            );

            let region = vk::ImageCopy {
                src_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                src_offset: vk::Offset3D {
                    x: vis.x as i32,
                    y: vis.y as i32,
                    z: 0,
                },
                dst_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                dst_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                extent: vk::Extent3D {
                    width: vis.width,
                    height: vis.height,
                    depth: 1,
                },
            };
            self.ctx.device.cmd_copy_image(
                self.command_buffer,
                src_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(&region),
            );

            // Return both images to their external owners in GENERAL. CEF
            // may reuse its source as soon as the callback returns.
            let release_source = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(our_qf)
                .dst_queue_family_index(ext_qf)
                .image(src_image)
                .subresource_range(subresource);
            let post_barrier = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::empty())
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(our_qf)
                .dst_queue_family_index(ext_qf)
                .image(dst_image)
                .subresource_range(subresource);
            self.ctx.device.cmd_pipeline_barrier(
                self.command_buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[release_source, post_barrier],
            );

            self.ctx
                .device
                .end_command_buffer(self.command_buffer)
                .map_err(|e| vk_err("vkEndCommandBuffer", e))?;
        }

        let wait_sems = [self.source_wait_sem];
        let wait_stages = [vk::PipelineStageFlags::TRANSFER];
        let signal_sems: Vec<vk::Semaphore> = self.export_ready_sem.into_iter().collect();
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&wait_sems)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(std::slice::from_ref(&self.command_buffer))
            .signal_semaphores(&signal_sems);

        let wait_start = Instant::now();
        unsafe {
            self.ctx.device.queue_submit(
                self.ctx.queue,
                std::slice::from_ref(&submit),
                self.copy_fence,
            )
        }
        .map_err(|e| vk_err("vkQueueSubmit(copy)", e))?;

        // A failed semaphore export must still wait for the submitted copy.
        let readiness = match self.export_ready_sem {
            Some(sem) => self.ctx.export_sync_fd_semaphore(sem),
            None => Ok(None),
        };
        self.ctx
            .finish_submission(self.copy_fence, "vkWaitForFences(copy)")?;
        let ready_sync_fd = readiness?;
        let copy_wait_us = wait_start.elapsed().as_micros() as u64;

        // Also attach the readiness sync_file to the owned DMA-BUF so both
        // explicit-sync and implicit-sync consumers observe complete writes.
        let pool_ref = if is_popup {
            &self.popup_pool
        } else {
            &self.pool
        };
        if let (Some(sync_fd), Some(slot)) = (ready_sync_fd.as_ref(), pool_ref.resource(slot_index))
        {
            let _ = dmabuf::import_sync_file(
                slot.dmabuf_fd.as_fd(),
                DMA_BUF_SYNC_WRITE,
                sync_fd.as_fd(),
            );
        }

        Ok((copy_wait_us, ready_sync_fd, dst_layout))
    }

    /// Acquire the newest `Ready` Omasium-owned slot (`Ready -> InUse`) and
    /// return an owned DMA-BUF + readiness sync_file handoff for Phase 2.4 or
    /// standalone verification.
    pub fn acquire_latest_ready(&mut self) -> Result<Option<OwnedFrameExport>, GpuError> {
        let Some((generation, slot_index, sequence)) = self.pool.acquire_latest_ready() else {
            return Ok(None);
        };
        let uuid = self.ctx.identity().device_uuid;
        let slot = self
            .pool
            .resource_mut(slot_index)
            .ok_or(GpuError::InvalidSlot {
                generation,
                slot_index,
            })?;
        let dmabuf_fd = dmabuf::dup_fd_cloexec(slot.dmabuf_fd.as_raw_fd())?;
        let ready_sync_fd = slot.ready_sync_fd.take();
        Ok(Some(OwnedFrameExport {
            pool_generation: generation,
            slot_index,
            sequence,
            layout: slot.layout,
            device_uuid: uuid,
            dmabuf_fd,
            ready_sync_fd,
        }))
    }

    /// Acquire a specific `Ready` slot (`Ready -> InUse`).
    pub fn acquire_slot(
        &mut self,
        generation: u64,
        slot_index: usize,
    ) -> Result<OwnedFrameExport, GpuError> {
        let sequence = self.pool.acquire_slot(generation, slot_index)?;
        let uuid = self.ctx.identity().device_uuid;
        let slot = self
            .pool
            .resource_mut(slot_index)
            .ok_or(GpuError::InvalidSlot {
                generation,
                slot_index,
            })?;
        let dmabuf_fd = dmabuf::dup_fd_cloexec(slot.dmabuf_fd.as_raw_fd())?;
        let ready_sync_fd = slot.ready_sync_fd.take();
        Ok(OwnedFrameExport {
            pool_generation: generation,
            slot_index,
            sequence,
            layout: slot.layout,
            device_uuid: uuid,
            dmabuf_fd,
            ready_sync_fd,
        })
    }

    /// Transition a specific `Ready` slot to `InUse` for steady-state cross-process
    /// IPC publication without duplicating its already-transferred DMA-BUF fd.
    /// The slot remains protected from producer overwrite until `release_slot` is called.
    pub fn mark_slot_in_use(
        &mut self,
        generation: u64,
        slot_index: usize,
    ) -> Result<(u64, Option<OwnedFd>), GpuError> {
        let sequence = self.pool.acquire_slot(generation, slot_index)?;
        let slot = self
            .pool
            .resource_mut(slot_index)
            .ok_or(GpuError::InvalidSlot {
                generation,
                slot_index,
            })?;
        let ready_sync_fd = slot.ready_sync_fd.take();
        Ok((sequence, ready_sync_fd))
    }

    /// Release an `InUse` slot back to the pool (`InUse -> Released -> Free`),
    /// or destroy it if it belonged to an earlier retired pool generation.
    pub fn release_slot(&mut self, generation: u64, slot_index: usize) -> Result<(), GpuError> {
        if let Some(retired_slot) = self.pool.release(generation, slot_index)? {
            self.destroy_slot(retired_slot, true);
        } else if let Some(slot) = self.pool.resource_mut(slot_index) {
            slot.ready_sync_fd = None;
        }
        Ok(())
    }

    /// Destroy all allocated owned slots (e.g. before checking baseline FD count).
    pub fn release_all_slots(&mut self) {
        self.release_all_popup_slots();
        let slots = self.pool.drain_all();
        for slot in slots {
            unsafe {
                self.ctx.device.destroy_image(slot.image, None);
                self.ctx.device.free_memory(slot.memory, None);
            }
            drop(slot.dmabuf_fd);
            drop(slot.ready_sync_fd);
        }
        self.live_owned_slot_images = 0;
        self.live_retired_slot_images = 0;
        self.active_extent = None;
    }
}

impl Drop for GpuFrameProducer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.ctx.device.device_wait_idle();
        }
        self.release_all_slots();
        unsafe {
            if let Some(sem) = self.export_ready_sem.take() {
                self.ctx.device.destroy_semaphore(sem, None);
            }
            self.ctx
                .device
                .destroy_semaphore(self.source_wait_sem, None);
            self.ctx.device.destroy_fence(self.copy_fence, None);
            self.ctx
                .device
                .destroy_command_pool(self.command_pool, None);
        }
    }
}

/// An Omasium-owned DMA-BUF image imported onto an independent consumer
/// `VkDevice` (mirroring how GPUI will import it in Phase 2.4).
pub struct ConsumerImportedImage {
    pub pool_generation: u64,
    pub slot_index: usize,
    pub sequence: u64,
    pub layout: FrameLayout,
    image: vk::Image,
    memory: vk::DeviceMemory,
    pending_sync_fd: Option<OwnedFd>,
    acquired_by_consumer_queue: bool,
    destroyed: bool,
}

/// Independent verification consumer running on its own `VkInstance` +
/// `VkDevice` to prove genuine cross-device DMA-BUF ownership and readback.
pub struct GpuFrameConsumer {
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    wait_sem: vk::Semaphore,
    staging_buffer: Option<(vk::Buffer, vk::DeviceMemory, u64)>,
    live_imported_images: usize,
    ctx: VulkanContext,
}

impl GpuFrameConsumer {
    /// Open an independent consumer Vulkan context matched to the producer's
    /// hardware GPU UUID.
    pub fn new_matching(expected_device: &GpuDeviceIdentity) -> Result<Self, GpuError> {
        let ctx = VulkanContext::new_hardware(Some(expected_device.device_uuid))?;
        if ctx.identity().device_uuid != expected_device.device_uuid {
            return Err(GpuError::DeviceMismatch {
                expected_uuid: expected_device.device_uuid,
                actual_uuid: ctx.identity().device_uuid,
            });
        }
        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(ctx.queue_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let command_pool = unsafe { ctx.device.create_command_pool(&pool_info, None) }
            .map_err(|e| vk_err("vkCreateCommandPool(consumer)", e))?;

        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffer = match unsafe { ctx.device.allocate_command_buffers(&alloc_info) } {
            Ok(bufs) => bufs[0],
            Err(e) => {
                unsafe { ctx.device.destroy_command_pool(command_pool, None) };
                return Err(vk_err("vkAllocateCommandBuffers(consumer)", e));
            }
        };

        let fence = match unsafe {
            ctx.device
                .create_fence(&vk::FenceCreateInfo::default(), None)
        } {
            Ok(f) => f,
            Err(e) => {
                unsafe { ctx.device.destroy_command_pool(command_pool, None) };
                return Err(vk_err("vkCreateFence(consumer)", e));
            }
        };

        let wait_sem = match unsafe {
            ctx.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
        } {
            Ok(s) => s,
            Err(e) => {
                unsafe {
                    ctx.device.destroy_fence(fence, None);
                    ctx.device.destroy_command_pool(command_pool, None);
                }
                return Err(vk_err("vkCreateSemaphore(consumer)", e));
            }
        };

        Ok(Self {
            command_pool,
            command_buffer,
            fence,
            wait_sem,
            staging_buffer: None,
            live_imported_images: 0,
            ctx,
        })
    }

    pub fn device_identity(&self) -> &GpuDeviceIdentity {
        self.ctx.identity()
    }

    pub fn live_imported_images(&self) -> usize {
        self.live_imported_images
    }

    /// Import an `OwnedFrameExport` onto this independent consumer `VkDevice`
    /// using the exact DRM modifier, offset, stride, and `SAMPLED | TRANSFER_SRC`
    /// usage that Phase 2.4 GPUI + verification readback require.
    pub fn import_owned_frame(
        &mut self,
        export: OwnedFrameExport,
    ) -> Result<ConsumerImportedImage, GpuError> {
        if export.device_uuid != self.ctx.identity().device_uuid {
            return Err(GpuError::DeviceMismatch {
                expected_uuid: self.ctx.identity().device_uuid,
                actual_uuid: export.device_uuid,
            });
        }
        let layout = export.layout;
        self.ctx.verify_single_plane_modifier(
            layout.modifier,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC,
            vk::ExternalMemoryFeatureFlags::IMPORTABLE,
            layout.width,
            layout.height,
        )?;

        // If no explicit sync_file accompanied the handoff, fall back to
        // exporting the DMA-BUF's kernel sync_file (fails closed if unsupported).
        let pending_sync_fd = match export.ready_sync_fd {
            Some(fd) => Some(fd),
            None => Some(dmabuf::export_sync_file(
                export.dmabuf_fd.as_fd(),
                DMA_BUF_SYNC_READ,
            )?),
        };

        let (image, memory) = self.ctx.import_dmabuf_image(
            export.dmabuf_fd,
            (layout.width, layout.height),
            layout.modifier,
            layout.offset,
            layout.stride,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC,
        )?;
        self.live_imported_images += 1;

        Ok(ConsumerImportedImage {
            pool_generation: export.pool_generation,
            slot_index: export.slot_index,
            sequence: export.sequence,
            layout,
            image,
            memory,
            pending_sync_fd,
            acquired_by_consumer_queue: false,
            destroyed: false,
        })
    }

    fn ensure_staging_buffer(
        &mut self,
        byte_len: u64,
    ) -> Result<(vk::Buffer, vk::DeviceMemory), GpuError> {
        if let Some((buf, mem, cap)) = self.staging_buffer
            && cap >= byte_len
        {
            return Ok((buf, mem));
        }
        if let Some((buf, mem, _)) = self.staging_buffer.take() {
            unsafe {
                self.ctx.device.destroy_buffer(buf, None);
                self.ctx.device.free_memory(mem, None);
            }
        }
        let buf_info = vk::BufferCreateInfo::default()
            .size(byte_len)
            .usage(vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buf = unsafe { self.ctx.device.create_buffer(&buf_info, None) }
            .map_err(|e| vk_err("vkCreateBuffer(staging)", e))?;
        let reqs = unsafe { self.ctx.device.get_buffer_memory_requirements(buf) };
        let mem_idx = self
            .ctx
            .find_memory_type(
                reqs.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .or_else(|| {
                self.ctx
                    .find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE)
            });
        let Some(mem_idx) = mem_idx else {
            unsafe { self.ctx.device.destroy_buffer(buf, None) };
            return Err(GpuError::InvalidLayout(
                "no host-visible memory type for verification readback".into(),
            ));
        };
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_idx);
        let mem = match unsafe { self.ctx.device.allocate_memory(&alloc, None) } {
            Ok(m) => m,
            Err(e) => {
                unsafe { self.ctx.device.destroy_buffer(buf, None) };
                return Err(vk_err("vkAllocateMemory(staging)", e));
            }
        };
        if let Err(e) = unsafe { self.ctx.device.bind_buffer_memory(buf, mem, 0) } {
            unsafe {
                self.ctx.device.free_memory(mem, None);
                self.ctx.device.destroy_buffer(buf, None);
            }
            return Err(vk_err("vkBindBufferMemory(staging)", e));
        }
        self.staging_buffer = Some((buf, mem, byte_len));
        Ok((buf, mem))
    }

    /// Verification-only readback: copy the consumer-imported GPU image into a
    /// host-visible staging buffer via `vkCmdCopyImageToBuffer` and return the
    /// raw BGRA8888 pixels.
    pub fn readback_bgra(
        &mut self,
        imported: &mut ConsumerImportedImage,
    ) -> Result<Vec<u8>, GpuError> {
        let width = imported.layout.width;
        let height = imported.layout.height;
        let byte_len = u64::from(width) * u64::from(height) * 4;
        let (staging_buf, staging_mem) = self.ensure_staging_buffer(byte_len)?;

        let wait_on_sem = if let Some(sync_fd) = imported.pending_sync_fd.take() {
            self.ctx.import_sync_fd_semaphore(self.wait_sem, sync_fd)?;
            true
        } else {
            false
        };

        unsafe {
            self.ctx
                .device
                .reset_fences(std::slice::from_ref(&self.fence))
                .map_err(|e| vk_err("vkResetFences(consumer)", e))?;
            self.ctx
                .device
                .reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                .map_err(|e| vk_err("vkResetCommandBuffer(consumer)", e))?;
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.ctx
                .device
                .begin_command_buffer(self.command_buffer, &begin)
                .map_err(|e| vk_err("vkBeginCommandBuffer(consumer)", e))?;

            let subresource = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };

            if !imported.acquired_by_consumer_queue {
                let acquire = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(self.ctx.external_queue_family())
                    .dst_queue_family_index(self.ctx.queue_family_index)
                    .image(imported.image)
                    .subresource_range(subresource);
                self.ctx.device.cmd_pipeline_barrier(
                    self.command_buffer,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    std::slice::from_ref(&acquire),
                );
            }

            let copy = vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                image_extent: vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                },
            };
            self.ctx.device.cmd_copy_image_to_buffer(
                self.command_buffer,
                imported.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                staging_buf,
                std::slice::from_ref(&copy),
            );

            let host_barrier = vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(staging_buf)
                .offset(0)
                .size(byte_len);
            self.ctx.device.cmd_pipeline_barrier(
                self.command_buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                std::slice::from_ref(&host_barrier),
                &[],
            );

            self.ctx
                .device
                .end_command_buffer(self.command_buffer)
                .map_err(|e| vk_err("vkEndCommandBuffer(consumer)", e))?;
        }

        let wait_sems = if wait_on_sem {
            vec![self.wait_sem]
        } else {
            Vec::new()
        };
        let wait_stages = if wait_on_sem {
            vec![vk::PipelineStageFlags::TRANSFER]
        } else {
            Vec::new()
        };
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&wait_sems)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(std::slice::from_ref(&self.command_buffer));

        unsafe {
            self.ctx
                .device
                .queue_submit(self.ctx.queue, std::slice::from_ref(&submit), self.fence)
                .map_err(|e| vk_err("vkQueueSubmit(consumer)", e))?;
        }
        self.ctx
            .finish_submission(self.fence, "vkWaitForFences(consumer)")?;
        imported.acquired_by_consumer_queue = true;

        let ptr = unsafe {
            self.ctx
                .device
                .map_memory(staging_mem, 0, byte_len, vk::MemoryMapFlags::empty())
        }
        .map_err(|e| vk_err("vkMapMemory(staging)", e))?;

        let mapped_range = vk::MappedMemoryRange::default()
            .memory(staging_mem)
            .offset(0)
            .size(vk::WHOLE_SIZE);
        let _ = unsafe {
            self.ctx
                .device
                .invalidate_mapped_memory_ranges(std::slice::from_ref(&mapped_range))
        };

        // SAFETY: `ptr` points to `byte_len` readable host-visible bytes after GPU fence wait.
        let mut out = vec![0u8; byte_len as usize];
        unsafe {
            std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), out.as_mut_ptr(), out.len());
            self.ctx.device.unmap_memory(staging_mem);
        }

        Ok(out)
    }

    /// Destroy a consumer-imported image and release its Vulkan handles.
    pub fn destroy_imported(&mut self, mut imported: ConsumerImportedImage) {
        if imported.destroyed {
            return;
        }
        unsafe {
            self.ctx.device.destroy_image(imported.image, None);
            self.ctx.device.free_memory(imported.memory, None);
        }
        drop(imported.pending_sync_fd.take());
        imported.destroyed = true;
        self.live_imported_images = self.live_imported_images.saturating_sub(1);
    }
}

impl Drop for GpuFrameConsumer {
    fn drop(&mut self) {
        unsafe {
            let _ = self.ctx.device.device_wait_idle();
            if let Some((buf, mem, _)) = self.staging_buffer.take() {
                self.ctx.device.destroy_buffer(buf, None);
                self.ctx.device.free_memory(mem, None);
            }
            self.ctx.device.destroy_semaphore(self.wait_sem, None);
            self.ctx.device.destroy_fence(self.fence, None);
            self.ctx
                .device
                .destroy_command_pool(self.command_pool, None);
        }
    }
}

/// Synthetic DMA-BUF producer running on a third independent `VkDevice`, used
/// by hardware tests to simulate Chromium writing into a reusable DMA-BUF,
/// attaching a `DMA_BUF_IOCTL_IMPORT_SYNC_FILE` fence, and immediately
/// overwriting the source buffer after `copy_from_borrowed` returns.
pub struct SyntheticSourceGenerator {
    coded_width: u32,
    coded_height: u32,
    image: vk::Image,
    memory: vk::DeviceMemory,
    dmabuf_fd: OwnedFd,
    layout: FrameLayout,
    staging_buf: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    export_sem: Option<vk::Semaphore>,
    ctx: VulkanContext,
}

impl SyntheticSourceGenerator {
    pub fn new(
        coded_width: u32,
        coded_height: u32,
        preferred_modifier: u64,
    ) -> Result<Self, GpuError> {
        let ctx = VulkanContext::new_hardware(None)?;
        let modifier =
            ctx.choose_owned_modifier(preferred_modifier, coded_width, coded_height, None)?;
        let usage = vk::ImageUsageFlags::TRANSFER_DST
            | vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC;
        let (image, memory, dmabuf_fd, layout) =
            ctx.create_exportable_image(coded_width, coded_height, modifier, usage)?;

        let byte_len = u64::from(coded_width) * u64::from(coded_height) * 4;
        let buf_info = vk::BufferCreateInfo::default()
            .size(byte_len)
            .usage(vk::BufferUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let staging_buf = unsafe { ctx.device.create_buffer(&buf_info, None) }
            .map_err(|e| vk_err("vkCreateBuffer(synthetic)", e))?;
        let reqs = unsafe { ctx.device.get_buffer_memory_requirements(staging_buf) };
        let mem_idx = ctx
            .find_memory_type(
                reqs.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .or_else(|| {
                ctx.find_memory_type(reqs.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE)
            })
            .ok_or_else(|| GpuError::InvalidLayout("no host-visible memory".into()))?;
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(mem_idx);
        let staging_mem = unsafe { ctx.device.allocate_memory(&alloc, None) }
            .map_err(|e| vk_err("vkAllocateMemory(synthetic)", e))?;
        unsafe { ctx.device.bind_buffer_memory(staging_buf, staging_mem, 0) }
            .map_err(|e| vk_err("vkBindBufferMemory(synthetic)", e))?;

        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(ctx.queue_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let command_pool = unsafe { ctx.device.create_command_pool(&pool_info, None) }
            .map_err(|e| vk_err("vkCreateCommandPool(synthetic)", e))?;
        let alloc_cmd = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffer = unsafe { ctx.device.allocate_command_buffers(&alloc_cmd) }
            .map_err(|e| vk_err("vkAllocateCommandBuffers(synthetic)", e))?[0];
        let fence = unsafe {
            ctx.device
                .create_fence(&vk::FenceCreateInfo::default(), None)
        }
        .map_err(|e| vk_err("vkCreateFence(synthetic)", e))?;
        let export_sem = if ctx.identity().sync_fd_exportable {
            Some(ctx.create_exportable_sync_semaphore()?)
        } else {
            None
        };

        Ok(Self {
            coded_width,
            coded_height,
            image,
            memory,
            dmabuf_fd,
            layout,
            staging_buf,
            staging_mem,
            command_pool,
            command_buffer,
            fence,
            export_sem,
            ctx,
        })
    }

    pub fn layout(&self) -> FrameLayout {
        self.layout
    }

    /// Upload BGRA pixels to the reusable synthetic DMA-BUF via the GPU,
    /// attach the resulting write `sync_file` to the DMA-BUF's `dma_resv`
    /// (mirroring Chromium's implicit-sync contract), and return a borrowed
    /// frame descriptor.
    pub fn upload_bgra(
        &mut self,
        bgra: &[u8],
        visible_rect: CropRect,
        wait_on_host: bool,
    ) -> Result<BorrowedDmaBufFrame, GpuError> {
        let byte_len = u64::from(self.coded_width) * u64::from(self.coded_height) * 4;
        if bgra.len() != byte_len as usize {
            return Err(GpuError::InvalidLayout(format!(
                "synthetic upload expected {byte_len} bytes, got {}",
                bgra.len()
            )));
        }

        // Wait for any previous upload before reusing the staging buffer.
        unsafe {
            let _ = self.ctx.device.queue_wait_idle(self.ctx.queue);
            let ptr = self
                .ctx
                .device
                .map_memory(self.staging_mem, 0, byte_len, vk::MemoryMapFlags::empty())
                .map_err(|e| vk_err("vkMapMemory(synthetic)", e))?;
            std::ptr::copy_nonoverlapping(bgra.as_ptr(), ptr.cast::<u8>(), bgra.len());
            let range = vk::MappedMemoryRange::default()
                .memory(self.staging_mem)
                .offset(0)
                .size(vk::WHOLE_SIZE);
            let _ = self
                .ctx
                .device
                .flush_mapped_memory_ranges(std::slice::from_ref(&range));
            self.ctx.device.unmap_memory(self.staging_mem);

            self.ctx
                .device
                .reset_fences(std::slice::from_ref(&self.fence))
                .map_err(|e| vk_err("vkResetFences(synthetic)", e))?;
            self.ctx
                .device
                .reset_command_buffer(self.command_buffer, vk::CommandBufferResetFlags::empty())
                .map_err(|e| vk_err("vkResetCommandBuffer(synthetic)", e))?;

            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.ctx
                .device
                .begin_command_buffer(self.command_buffer, &begin)
                .map_err(|e| vk_err("vkBeginCommandBuffer(synthetic)", e))?;

            let subresource = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };

            let to_dst = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(self.image)
                .subresource_range(subresource);
            self.ctx.device.cmd_pipeline_barrier(
                self.command_buffer,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                std::slice::from_ref(&to_dst),
            );

            let copy = vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                image_extent: vk::Extent3D {
                    width: self.coded_width,
                    height: self.coded_height,
                    depth: 1,
                },
            };
            self.ctx.device.cmd_copy_buffer_to_image(
                self.command_buffer,
                self.staging_buf,
                self.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                std::slice::from_ref(&copy),
            );

            let release = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::empty())
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(self.ctx.queue_family_index)
                .dst_queue_family_index(self.ctx.external_queue_family())
                .image(self.image)
                .subresource_range(subresource);
            self.ctx.device.cmd_pipeline_barrier(
                self.command_buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                std::slice::from_ref(&release),
            );

            self.ctx
                .device
                .end_command_buffer(self.command_buffer)
                .map_err(|e| vk_err("vkEndCommandBuffer(synthetic)", e))?;
        }

        let signal_sems: Vec<vk::Semaphore> = self.export_sem.into_iter().collect();
        let submit = vk::SubmitInfo::default()
            .command_buffers(std::slice::from_ref(&self.command_buffer))
            .signal_semaphores(&signal_sems);
        unsafe {
            self.ctx
                .device
                .queue_submit(self.ctx.queue, std::slice::from_ref(&submit), self.fence)
                .map_err(|e| vk_err("vkQueueSubmit(synthetic)", e))?;
        }

        if let Some(sem) = self.export_sem
            && let Some(sync_fd) = self.ctx.export_sync_fd_semaphore(sem)?
        {
            dmabuf::import_sync_file(self.dmabuf_fd.as_fd(), DMA_BUF_SYNC_WRITE, sync_fd.as_fd())?;
        }

        if wait_on_host {
            unsafe {
                self.ctx
                    .device
                    .wait_for_fences(std::slice::from_ref(&self.fence), true, FENCE_TIMEOUT_NS)
                    .map_err(|e| vk_err("vkWaitForFences(synthetic)", e))?;
            }
        }

        Ok(BorrowedDmaBufFrame {
            format: PixelFormat::Bgra8888,
            coded_width: self.coded_width,
            coded_height: self.coded_height,
            visible_rect,
            modifier: self.layout.modifier,
            plane_count: 1,
            plane: BorrowedDmaBufPlane {
                fd: self.dmabuf_fd.as_raw_fd(),
                offset: self.layout.offset,
                stride: self.layout.stride as u32,
                size: self.layout.allocation_size,
            },
            extra_planes: [None; 3],
        })
    }
}

impl Drop for SyntheticSourceGenerator {
    fn drop(&mut self) {
        unsafe {
            let _ = self.ctx.device.device_wait_idle();
            if let Some(sem) = self.export_sem.take() {
                self.ctx.device.destroy_semaphore(sem, None);
            }
            self.ctx.device.destroy_fence(self.fence, None);
            self.ctx
                .device
                .destroy_command_pool(self.command_pool, None);
            self.ctx.device.destroy_buffer(self.staging_buf, None);
            self.ctx.device.free_memory(self.staging_mem, None);
            self.ctx.device.destroy_image(self.image, None);
            self.ctx.device.free_memory(self.memory, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_modifier_candidates_prefer_intel_tiled_before_linear() {
        let candidates = owned_modifier_candidates(0xdead_beef);
        assert_eq!(candidates[0], 0xdead_beef);
        let pos = |m: u64| candidates.iter().position(|&x| x == m).unwrap();
        assert!(pos(I915_FORMAT_MOD_4_TILED) < pos(DRM_FORMAT_MOD_LINEAR));
        assert!(pos(I915_FORMAT_MOD_Y_TILED) < pos(DRM_FORMAT_MOD_LINEAR));
        assert!(pos(I915_FORMAT_MOD_X_TILED) < pos(DRM_FORMAT_MOD_LINEAR));
        assert_eq!(
            dmabuf::modifier_name(I915_FORMAT_MOD_Y_TILED),
            "I915_FORMAT_MOD_Y_TILED"
        );
        assert_eq!(
            dmabuf::modifier_name(I915_FORMAT_MOD_4_TILED),
            "I915_FORMAT_MOD_4_TILED"
        );
    }

    #[test]
    fn hardware_device_priority_prefers_real_gpus_over_virtual_and_cpu() {
        assert!(
            hardware_device_priority(vk::PhysicalDeviceType::INTEGRATED_GPU)
                < hardware_device_priority(vk::PhysicalDeviceType::VIRTUAL_GPU)
        );
        assert!(
            hardware_device_priority(vk::PhysicalDeviceType::DISCRETE_GPU)
                < hardware_device_priority(vk::PhysicalDeviceType::VIRTUAL_GPU)
        );
        assert!(
            hardware_device_priority(vk::PhysicalDeviceType::VIRTUAL_GPU)
                < hardware_device_priority(vk::PhysicalDeviceType::CPU)
        );
    }
}
