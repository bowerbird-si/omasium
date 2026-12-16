//! Host environment and Vulkan adapter capability queries, kept strictly
//! separate from observations gathered inside the CEF subprocess.
use ash::vk;
use omasium::diagnostics::{
    AdapterCapabilities, AdapterExtensions, AdapterProbeStatus, HostEnvironment,
    ModifierCapability, SyncFileCapabilities, drm_modifier_name, format_modifier,
};
use std::collections::BTreeSet;
use std::env;
use std::ffi::{CStr, c_char};
use std::fs::{self, OpenOptions};
use std::path::Path;

pub fn host_environment() -> HostEnvironment {
    let wayland_display_present = env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    HostEnvironment {
        arch: env::consts::ARCH.to_owned(),
        os: read_os_pretty_name(),
        kernel: fs::read_to_string("/proc/sys/kernel/osrelease")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
        page_bytes: linux_page_size(),
        desktop: env::var("XDG_CURRENT_DESKTOP")
            .ok()
            .filter(|s| !s.is_empty()),
        session_type: env::var("XDG_SESSION_TYPE").ok().filter(|s| !s.is_empty()),
        wayland_display_present,
        ozone_platform: if wayland_display_present {
            "wayland".into()
        } else {
            "headless".into()
        },
        drm_render_nodes_accessible: accessible_drm_render_nodes(),
    }
}

fn read_os_pretty_name() -> Option<String> {
    let content = fs::read_to_string("/etc/os-release").ok()?;
    for line in content.lines() {
        if let Some(value) = line.strip_prefix("PRETTY_NAME=") {
            return Some(value.trim().trim_matches('"').to_owned());
        }
    }
    None
}

fn linux_page_size() -> usize {
    const AT_PAGESZ: usize = 6;
    let Ok(auxv) = fs::read("/proc/self/auxv") else {
        return 4096;
    };
    let word = std::mem::size_of::<usize>();
    for entry in auxv.chunks_exact(word * 2) {
        let key = usize::from_ne_bytes(entry[..word].try_into().unwrap());
        let val = usize::from_ne_bytes(entry[word..].try_into().unwrap());
        if key == AT_PAGESZ && val > 0 {
            return val;
        }
        if key == 0 {
            break;
        }
    }
    4096
}

fn accessible_drm_render_nodes() -> Vec<String> {
    let Ok(entries) = fs::read_dir(Path::new("/dev/dri")) else {
        return Vec::new();
    };
    let mut nodes = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("renderD") {
            continue;
        }
        let path = entry.path();
        if OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .is_ok()
        {
            nodes.push(path.display().to_string());
        }
    }
    nodes.sort();
    nodes
}

/// Query host Vulkan adapter capabilities without creating a Vulkan device or swapchain.
/// `modifier_targets` is a slice of `(vk_format_name, drm_modifier)` pairs observed by CEF.
pub fn probe_vulkan(modifier_targets: &[(&str, u64)]) -> AdapterCapabilities {
    // SAFETY: Loading libvulkan.so.1 through ash's dynamic loader.
    let entry = match unsafe { ash::Entry::load() } {
        Ok(entry) => entry,
        Err(error) => {
            return AdapterCapabilities::unavailable(format!("Vulkan loader unavailable: {error}"));
        }
    };

    let instance_version = match unsafe { entry.try_enumerate_instance_version() } {
        Ok(Some(v)) => v,
        _ => vk::API_VERSION_1_0,
    };
    let requested_api = if instance_version >= vk::API_VERSION_1_2 {
        vk::API_VERSION_1_2
    } else if instance_version >= vk::API_VERSION_1_1 {
        vk::API_VERSION_1_1
    } else {
        vk::API_VERSION_1_0
    };

    let app_name = c"omasium-frame-diag";
    let app_info = vk::ApplicationInfo::default()
        .application_name(app_name)
        .api_version(requested_api);
    let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);

    // SAFETY: Standard headless Vulkan instance creation with no extensions.
    let instance = match unsafe { entry.create_instance(&create_info, None) } {
        Ok(instance) => instance,
        Err(error) => {
            return AdapterCapabilities::unavailable(format!(
                "Vulkan instance creation failed: {error}"
            ));
        }
    };

    let result = query_instance(&instance, requested_api, modifier_targets);
    // SAFETY: All queries using `instance` have completed.
    unsafe { instance.destroy_instance(None) };
    result
}

fn query_instance(
    instance: &ash::Instance,
    instance_api: u32,
    modifier_targets: &[(&str, u64)],
) -> AdapterCapabilities {
    let devices = match unsafe { instance.enumerate_physical_devices() } {
        Ok(devices) if !devices.is_empty() => devices,
        Ok(_) => return AdapterCapabilities::unavailable("no Vulkan physical devices found"),
        Err(error) => {
            return AdapterCapabilities::unavailable(format!(
                "failed to enumerate Vulkan physical devices: {error}"
            ));
        }
    };

    let best = devices
        .into_iter()
        .min_by_key(|&pdev| {
            let props = unsafe { instance.get_physical_device_properties(pdev) };
            device_priority(props.device_type)
        })
        .expect("non-empty device list");

    let ext_names: BTreeSet<String> =
        match unsafe { instance.enumerate_device_extension_properties(best) } {
            Ok(list) => list.iter().map(|e| c_string(&e.extension_name)).collect(),
            Err(_) => BTreeSet::new(),
        };

    let extensions = AdapterExtensions {
        external_memory_fd: ext_names.contains("VK_KHR_external_memory_fd"),
        external_memory_dma_buf: ext_names.contains("VK_EXT_external_memory_dma_buf"),
        image_drm_format_modifier: ext_names.contains("VK_EXT_image_drm_format_modifier"),
        external_semaphore_fd: ext_names.contains("VK_KHR_external_semaphore_fd"),
    };

    let base_props = unsafe { instance.get_physical_device_properties(best) };
    let effective_api = base_props.api_version.min(instance_api);

    let (driver, driver_info) = if effective_api >= vk::API_VERSION_1_1
        && (base_props.api_version >= vk::API_VERSION_1_2
            || ext_names.contains("VK_KHR_driver_properties"))
    {
        let mut driver_props = vk::PhysicalDeviceDriverProperties::default();
        let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut driver_props);
        unsafe { instance.get_physical_device_properties2(best, &mut props2) };
        let name = c_string(&driver_props.driver_name);
        let info = c_string(&driver_props.driver_info);
        (
            (!name.is_empty()).then_some(name),
            (!info.is_empty()).then_some(info),
        )
    } else {
        (None, None)
    };

    let gpu_name = c_string(&base_props.device_name);
    let is_software = base_props.device_type == vk::PhysicalDeviceType::CPU
        || gpu_name.to_ascii_lowercase().contains("llvmpipe")
        || gpu_name.to_ascii_lowercase().contains("swiftshader");
    let (status, reason) = if is_software {
        (
            AdapterProbeStatus::SoftwareOnly,
            Some("only a software Vulkan adapter is accessible".to_owned()),
        )
    } else {
        (AdapterProbeStatus::Available, None)
    };

    let sync_file_semaphore =
        if effective_api >= vk::API_VERSION_1_1 && extensions.external_semaphore_fd {
            let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
                .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
            let mut props = vk::ExternalSemaphoreProperties::default();
            unsafe {
                instance.get_physical_device_external_semaphore_properties(best, &info, &mut props)
            };
            Some(SyncFileCapabilities {
                importable: props
                    .external_semaphore_features
                    .contains(vk::ExternalSemaphoreFeatureFlags::IMPORTABLE),
                exportable: props
                    .external_semaphore_features
                    .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE),
            })
        } else {
            None
        };

    let mut modifier_queries = Vec::new();
    let mut seen = BTreeSet::new();
    for &(format_name, modifier) in modifier_targets {
        if !seen.insert((format_name, modifier)) {
            continue;
        }
        modifier_queries.push(query_modifier(
            instance,
            best,
            effective_api,
            &extensions,
            format_name,
            modifier,
        ));
    }

    AdapterCapabilities {
        status,
        reason,
        api: "vulkan".into(),
        gpu: (!gpu_name.is_empty()).then_some(gpu_name),
        device_type: Some(device_type_label(base_props.device_type).to_owned()),
        is_software: Some(is_software),
        vendor_id: Some(format!("0x{:04x}", base_props.vendor_id)),
        device_id: Some(format!("0x{:04x}", base_props.device_id)),
        driver,
        driver_info,
        api_version: Some(format!(
            "{}.{}.{}",
            vk::api_version_major(base_props.api_version),
            vk::api_version_minor(base_props.api_version),
            vk::api_version_patch(base_props.api_version),
        )),
        extensions,
        sync_file_semaphore,
        modifier_queries,
    }
}

fn query_modifier(
    instance: &ash::Instance,
    pdev: vk::PhysicalDevice,
    effective_api: u32,
    extensions: &AdapterExtensions,
    format_name: &str,
    modifier: u64,
) -> ModifierCapability {
    let modifier_hex = format_modifier(modifier);
    let modifier_name = drm_modifier_name(modifier).map(str::to_owned);
    if effective_api < vk::API_VERSION_1_1
        || !extensions.external_memory_fd
        || !extensions.external_memory_dma_buf
        || !extensions.image_drm_format_modifier
    {
        return ModifierCapability {
            format: format_name.to_owned(),
            modifier: modifier_hex,
            modifier_name,
            supported: false,
            plane_count: None,
            dma_buf_importable: false,
            dma_buf_exportable: false,
            sampled: false,
            transfer_src: false,
            transfer_dst_and_sampled: false,
        };
    }

    let vk_format = match format_name {
        "R8G8B8A8_UNORM" => vk::Format::R8G8B8A8_UNORM,
        _ => vk::Format::B8G8R8A8_UNORM,
    };

    let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
    let mut format_props = vk::FormatProperties2::default().push_next(&mut list);
    unsafe { instance.get_physical_device_format_properties2(pdev, vk_format, &mut format_props) };

    let mut plane_count = None;
    if list.drm_format_modifier_count > 0 {
        let mut entries = vec![
            vk::DrmFormatModifierPropertiesEXT::default();
            list.drm_format_modifier_count as usize
        ];
        let mut list2 = vk::DrmFormatModifierPropertiesListEXT {
            drm_format_modifier_count: entries.len() as u32,
            p_drm_format_modifier_properties: entries.as_mut_ptr(),
            ..Default::default()
        };
        let mut format_props2 = vk::FormatProperties2::default().push_next(&mut list2);
        unsafe {
            instance.get_physical_device_format_properties2(pdev, vk_format, &mut format_props2);
        }
        if let Some(found) = entries
            .iter()
            .find(|entry| entry.drm_format_modifier == modifier)
        {
            plane_count = Some(found.drm_format_modifier_plane_count);
        }
    }

    let check_usage = |usage: vk::ImageUsageFlags| -> (bool, bool, bool) {
        let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(vk_format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .push_next(&mut mod_info)
            .push_next(&mut ext_info);
        let mut ext_props = vk::ExternalImageFormatProperties::default();
        let mut img_props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
        let res = unsafe {
            instance.get_physical_device_image_format_properties2(pdev, &info, &mut img_props)
        };
        if res.is_err() {
            return (false, false, false);
        }
        let features = ext_props
            .external_memory_properties
            .external_memory_features;
        (
            true,
            features.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE),
            features.contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE),
        )
    };

    let (sampled, sampled_imp, sampled_exp) = check_usage(vk::ImageUsageFlags::SAMPLED);
    let (transfer_src, tsrc_imp, tsrc_exp) = check_usage(vk::ImageUsageFlags::TRANSFER_SRC);
    let (transfer_dst_and_sampled, tdst_imp, tdst_exp) =
        check_usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED);

    ModifierCapability {
        format: format_name.to_owned(),
        modifier: modifier_hex,
        modifier_name,
        supported: plane_count.is_some() && (sampled || transfer_src || transfer_dst_and_sampled),
        plane_count,
        dma_buf_importable: sampled_imp || tsrc_imp || tdst_imp,
        dma_buf_exportable: sampled_exp || tsrc_exp || tdst_exp,
        sampled,
        transfer_src,
        transfer_dst_and_sampled,
    }
}

fn device_priority(kind: vk::PhysicalDeviceType) -> u8 {
    match kind {
        vk::PhysicalDeviceType::DISCRETE_GPU => 0,
        vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
        vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
        vk::PhysicalDeviceType::OTHER => 3,
        vk::PhysicalDeviceType::CPU => 4,
        _ => 5,
    }
}

fn device_type_label(kind: vk::PhysicalDeviceType) -> &'static str {
    match kind {
        vk::PhysicalDeviceType::DISCRETE_GPU => "discrete_gpu",
        vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated_gpu",
        vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual_gpu",
        vk::PhysicalDeviceType::CPU => "cpu",
        _ => "other",
    }
}

fn c_string(bytes: &[c_char]) -> String {
    let ptr = bytes.as_ptr();
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: Vulkan guarantees fixed-size NUL-terminated UTF-8/ASCII strings.
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .trim()
        .to_owned()
}
