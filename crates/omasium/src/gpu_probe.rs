//! Zero-link Linux GPU backend probing via `dlopen("libvulkan.so.1")`.
//!
//! Runs before CEF initializes Chromium's GPU process so Omasium can detect
//! whether a real hardware Vulkan ICD is usable without adding a link-time
//! dependency on `libvulkan.so.1` or accidentally selecting a software ICD
//! (`llvmpipe`, `lavapipe`, `swiftshader`, `softpipe`, `dozen`) or crashing
//! under WSL / `LIBGL_ALWAYS_SOFTWARE=1`.

use serde::{Deserialize, Serialize};

/// Explicit user override for Linux CEF GPU backend selection.
///
/// Supported values:
/// - `vulkan` / `angle-vulkan` — force default hardware Vulkan path
/// - `gl` / `angle-gl` — force ANGLE OpenGL backend (`--use-gl=angle --use-angle=gl`)
/// - `software` / `cpu` — force software compositing (`--disable-gpu --disable-gpu-compositing`)
/// - `swiftshader` — explicitly opt into ANGLE SwiftShader
pub const LINUX_GPU_ENV: &str = "OMASIUM_LINUX_GPU";

/// Vulkan physical device type classification (mirrors `VkPhysicalDeviceType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VulkanDeviceKind {
    Other,
    IntegratedGpu,
    DiscreteGpu,
    VirtualGpu,
    Cpu,
}

impl VulkanDeviceKind {
    pub fn from_raw(raw: u32) -> Self {
        match raw {
            1 => Self::IntegratedGpu,
            2 => Self::DiscreteGpu,
            3 => Self::VirtualGpu,
            4 => Self::Cpu,
            _ => Self::Other,
        }
    }

    pub fn is_hardware_gpu(self) -> bool {
        matches!(self, Self::IntegratedGpu | Self::DiscreteGpu)
    }
}

/// Summary of one Vulkan physical device returned by the zero-link loader probe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbedVulkanDevice {
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub api_version: u32,
    pub device_kind: VulkanDeviceKind,
    pub is_software_icd: bool,
}

impl ProbedVulkanDevice {
    pub fn is_usable_hardware(&self) -> bool {
        self.device_kind.is_hardware_gpu() && !self.is_software_icd
    }
}

/// Selected CEF GPU backend policy for Linux startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinuxCefGpuBackend {
    /// Hardware Vulkan ICD verified; keep default zero-copy Vulkan/Wayland path.
    AngleVulkan,
    /// No usable hardware Vulkan ICD (or software Vulkan ICD only), but GL may work.
    AngleGl,
    /// Software-only environment (WSL, `LIBGL_ALWAYS_SOFTWARE`, or explicit override).
    SoftwareCompositing,
    /// Explicitly requested ANGLE SwiftShader (`OMASIUM_LINUX_GPU=swiftshader`).
    ExplicitSwiftShader,
}

/// Environment snapshot driving pure backend policy decisions (unit-testable).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuProbeEnv {
    pub override_backend: Option<String>,
    pub is_wsl: bool,
    pub libgl_always_software: bool,
    pub has_vulkan_device_override: bool,
    pub dri_prime: Option<String>,
    pub wayland_display: bool,
    pub x11_display: bool,
}

/// Structured diagnostic report returned by [`probe_linux_gpu_backend`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxGpuProbeReport {
    pub backend: LinuxCefGpuBackend,
    pub reason: String,
    pub loader_available: bool,
    pub hardware_vulkan_device: Option<String>,
    pub devices: Vec<ProbedVulkanDevice>,
    pub is_wsl: bool,
    pub libgl_always_software: bool,
    pub explicit_override: Option<String>,
    pub cef_switches: Vec<(String, Option<String>)>,
}

/// Returns `true` if a Vulkan physical device name identifies a known software,
/// CPU, or paravirtualized translation ICD that must not be treated as native
/// hardware Vulkan.
pub fn is_software_icd_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    const SOFTWARE_MARKERS: &[&str] = &[
        "llvmpipe",
        "lavapipe",
        "swiftshader",
        "softpipe",
        "swrast",
        "microsoft direct3d12",
        "dozen",
        "virgl",
        "venus",
        "virtio",
        "zink",
    ];
    SOFTWARE_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Returns the Chromium/CEF command-line switches for a selected backend.
pub fn cef_switches_for_backend(backend: LinuxCefGpuBackend) -> Vec<(String, Option<String>)> {
    match backend {
        LinuxCefGpuBackend::AngleVulkan => Vec::new(),
        LinuxCefGpuBackend::AngleGl => vec![
            ("use-gl".into(), Some("angle".into())),
            ("use-angle".into(), Some("gl".into())),
        ],
        LinuxCefGpuBackend::SoftwareCompositing => vec![
            ("disable-gpu".into(), None),
            ("disable-gpu-compositing".into(), None),
        ],
        LinuxCefGpuBackend::ExplicitSwiftShader => vec![
            ("use-gl".into(), Some("angle".into())),
            ("use-angle".into(), Some("swiftshader".into())),
            ("enable-unsafe-swiftshader".into(), None),
        ],
    }
}

/// Pure policy resolver combining probed Vulkan devices and host environment.
pub fn decide_linux_gpu_backend(
    loader_available: bool,
    devices: Vec<ProbedVulkanDevice>,
    env: &GpuProbeEnv,
) -> LinuxGpuProbeReport {
    let hardware_vulkan_device = devices
        .iter()
        .find(|d| d.is_usable_hardware())
        .map(|d| d.name.clone());

    if let Some(raw_override) = env.override_backend.as_deref() {
        let normalized = raw_override.trim().to_ascii_lowercase();
        let parsed = match normalized.as_str() {
            "vulkan" | "angle-vulkan" | "hw" | "hardware" => Some((
                LinuxCefGpuBackend::AngleVulkan,
                format!("explicit {LINUX_GPU_ENV}={raw_override}"),
            )),
            "gl" | "angle-gl" | "opengl" => Some((
                LinuxCefGpuBackend::AngleGl,
                format!("explicit {LINUX_GPU_ENV}={raw_override}"),
            )),
            "software" | "cpu" | "disable-gpu" => Some((
                LinuxCefGpuBackend::SoftwareCompositing,
                format!("explicit {LINUX_GPU_ENV}={raw_override}"),
            )),
            "swiftshader" => Some((
                LinuxCefGpuBackend::ExplicitSwiftShader,
                format!("explicit {LINUX_GPU_ENV}={raw_override}"),
            )),
            _ => None,
        };
        if let Some((backend, reason)) = parsed {
            return LinuxGpuProbeReport {
                backend,
                reason,
                loader_available,
                hardware_vulkan_device,
                devices,
                is_wsl: env.is_wsl,
                libgl_always_software: env.libgl_always_software,
                explicit_override: Some(raw_override.trim().to_owned()),
                cef_switches: cef_switches_for_backend(backend),
            };
        }
    }

    if env.libgl_always_software {
        let backend = LinuxCefGpuBackend::SoftwareCompositing;
        return LinuxGpuProbeReport {
            backend,
            reason: "LIBGL_ALWAYS_SOFTWARE is set; selecting software compositing".into(),
            loader_available,
            hardware_vulkan_device,
            devices,
            is_wsl: env.is_wsl,
            libgl_always_software: true,
            explicit_override: None,
            cef_switches: cef_switches_for_backend(backend),
        };
    }

    if env.is_wsl {
        let backend = LinuxCefGpuBackend::SoftwareCompositing;
        return LinuxGpuProbeReport {
            backend,
            reason: "WSL kernel detected without native hardware DMA-BUF Vulkan path; selecting software compositing".into(),
            loader_available,
            hardware_vulkan_device,
            devices,
            is_wsl: true,
            libgl_always_software: false,
            explicit_override: None,
            cef_switches: cef_switches_for_backend(backend),
        };
    }

    if let Some(hw_name) = hardware_vulkan_device.clone() {
        let backend = LinuxCefGpuBackend::AngleVulkan;
        let reason = if env.has_vulkan_device_override {
            format!("verified hardware Vulkan ICD ({hw_name}) with user Vulkan selector env")
        } else if let Some(prime) = env.dri_prime.as_deref() {
            format!("verified hardware Vulkan ICD ({hw_name}) with DRI_PRIME={prime}")
        } else {
            format!("verified hardware Vulkan ICD ({hw_name})")
        };
        return LinuxGpuProbeReport {
            backend,
            reason,
            loader_available,
            hardware_vulkan_device,
            devices,
            is_wsl: false,
            libgl_always_software: false,
            explicit_override: None,
            cef_switches: cef_switches_for_backend(backend),
        };
    }

    // No usable hardware Vulkan ICD found.
    let (backend, reason) = if !env.wayland_display && !env.x11_display {
        (
            LinuxCefGpuBackend::SoftwareCompositing,
            "no display server and no hardware Vulkan ICD; selecting software compositing".into(),
        )
    } else if !loader_available {
        (
            LinuxCefGpuBackend::AngleGl,
            "libvulkan.so.1 unavailable; falling back to ANGLE OpenGL".into(),
        )
    } else if devices.is_empty() {
        (
            LinuxCefGpuBackend::AngleGl,
            "Vulkan loader reported zero physical devices; falling back to ANGLE OpenGL".into(),
        )
    } else {
        let names: Vec<&str> = devices.iter().map(|d| d.name.as_str()).collect();
        (
            LinuxCefGpuBackend::AngleGl,
            format!(
                "only software/virtual Vulkan ICDs found ({}); falling back to ANGLE OpenGL",
                names.join(", ")
            ),
        )
    };

    LinuxGpuProbeReport {
        backend,
        reason,
        loader_available,
        hardware_vulkan_device: None,
        devices,
        is_wsl: false,
        libgl_always_software: false,
        explicit_override: None,
        cef_switches: cef_switches_for_backend(backend),
    }
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        let trimmed = v.trim();
        !trimmed.is_empty()
            && trimmed != "0"
            && !trimmed.eq_ignore_ascii_case("false")
            && !trimmed.eq_ignore_ascii_case("no")
    })
}

fn detect_wsl() -> bool {
    if std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some() {
        return true;
    }
    #[cfg(target_os = "linux")]
    if let Ok(osrelease) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
        let lower = osrelease.to_ascii_lowercase();
        if lower.contains("microsoft") || lower.contains("wsl") {
            return true;
        }
    }
    false
}

/// Collects the current process environment relevant to GPU backend selection.
pub fn collect_probe_env() -> GpuProbeEnv {
    let override_backend = std::env::var(LINUX_GPU_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let has_vulkan_device_override = [
        "MESA_VK_DEVICE_SELECT",
        "VK_ICD_FILENAMES",
        "VK_DRIVER_FILES",
        "VK_LOADER_DRIVERS_SELECT",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty()));
    let dri_prime = std::env::var("DRI_PRIME")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    GpuProbeEnv {
        override_backend,
        is_wsl: detect_wsl(),
        libgl_always_software: env_truthy("LIBGL_ALWAYS_SOFTWARE"),
        has_vulkan_device_override,
        dri_prime,
        wayland_display: std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
        x11_display: std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()),
    }
}

/// Probes `libvulkan.so.1` via zero-link `dlopen` and resolves the safest
/// Linux CEF GPU backend policy.
pub fn probe_linux_gpu_backend() -> LinuxGpuProbeReport {
    let env = collect_probe_env();
    let (loader_available, devices) = dlopen_probe_vulkan_devices();
    decide_linux_gpu_backend(loader_available, devices, &env)
}

#[cfg(target_os = "linux")]
fn dlopen_probe_vulkan_devices() -> (bool, Vec<ProbedVulkanDevice>) {
    use std::ffi::{CStr, c_char, c_void};
    use std::ptr;

    const VK_SUCCESS: i32 = 0;
    const VK_INCOMPLETE: i32 = 5;
    const VK_STRUCTURE_TYPE_APPLICATION_INFO: u32 = 0;
    const VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO: u32 = 1;
    const VK_API_VERSION_1_0: u32 = 1 << 22;

    #[repr(C)]
    struct VkApplicationInfo {
        s_type: u32,
        p_next: *const c_void,
        p_application_name: *const c_char,
        application_version: u32,
        p_engine_name: *const c_char,
        engine_version: u32,
        api_version: u32,
    }

    #[repr(C)]
    struct VkInstanceCreateInfo {
        s_type: u32,
        p_next: *const c_void,
        flags: u32,
        p_application_info: *const VkApplicationInfo,
        enabled_layer_count: u32,
        pp_enabled_layer_names: *const *const c_char,
        enabled_extension_count: u32,
        pp_enabled_extension_names: *const *const c_char,
    }

    /// Exact Vulkan 1.0 `VkPhysicalDeviceProperties` prefix + generous trailing
    /// padding so `vkGetPhysicalDeviceProperties` (824 bytes on 64-bit) writes
    /// strictly inside stack bounds.
    #[repr(C)]
    struct VkPhysicalDevicePropertiesBuf {
        api_version: u32,
        driver_version: u32,
        vendor_id: u32,
        device_id: u32,
        device_type: u32,
        device_name: [c_char; 256],
        pipeline_cache_uuid: [u8; 16],
        _limits_and_sparse_padding: [u64; 128],
    }

    type PfnVoidFunction = Option<unsafe extern "C" fn()>;
    type PfnGetInstanceProcAddr =
        unsafe extern "C" fn(instance: *mut c_void, p_name: *const c_char) -> PfnVoidFunction;
    type PfnCreateInstance = unsafe extern "C" fn(
        p_create_info: *const VkInstanceCreateInfo,
        p_allocator: *const c_void,
        p_instance: *mut *mut c_void,
    ) -> i32;
    type PfnDestroyInstance =
        unsafe extern "C" fn(instance: *mut c_void, p_allocator: *const c_void);
    type PfnEnumeratePhysicalDevices = unsafe extern "C" fn(
        instance: *mut c_void,
        p_physical_device_count: *mut u32,
        p_physical_devices: *mut *mut c_void,
    ) -> i32;
    type PfnGetPhysicalDeviceProperties = unsafe extern "C" fn(
        physical_device: *mut c_void,
        p_properties: *mut VkPhysicalDevicePropertiesBuf,
    );

    struct DlGuard(*mut c_void);
    impl Drop for DlGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was opened with `dlopen` and not yet closed.
                unsafe {
                    libc::dlclose(self.0);
                }
            }
        }
    }

    struct InstanceGuard {
        instance: *mut c_void,
        destroy: PfnDestroyInstance,
    }
    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            if !self.instance.is_null() {
                // SAFETY: `instance` was created by `vkCreateInstance` from the
                // still-open `DlGuard` handle (declared earlier, dropped later).
                unsafe {
                    (self.destroy)(self.instance, ptr::null());
                }
            }
        }
    }

    // SAFETY: `libvulkan.so.1` is loaded dynamically with RTLD_LAZY | RTLD_LOCAL.
    let lib = unsafe {
        libc::dlopen(
            c"libvulkan.so.1".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL,
        )
    };
    if lib.is_null() {
        return (false, Vec::new());
    }
    let _dl_guard = DlGuard(lib);

    // SAFETY: resolving `vkGetInstanceProcAddr` from the open Vulkan loader.
    let raw_get_proc = unsafe { libc::dlsym(lib, c"vkGetInstanceProcAddr".as_ptr()) };
    if raw_get_proc.is_null() {
        return (false, Vec::new());
    }
    // SAFETY: `vkGetInstanceProcAddr` matches the Vulkan 1.0 C ABI signature.
    let get_proc: PfnGetInstanceProcAddr = unsafe { std::mem::transmute(raw_get_proc) };

    let Some(raw_create) =
        // SAFETY: global command lookup with null instance per Vulkan spec.
        (unsafe { get_proc(ptr::null_mut(), c"vkCreateInstance".as_ptr()) })
    else {
        return (true, Vec::new());
    };
    // SAFETY: `vkCreateInstance` matches Vulkan 1.0 C ABI.
    let create_instance: PfnCreateInstance = unsafe { std::mem::transmute(raw_create) };

    let app_info = VkApplicationInfo {
        s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
        p_next: ptr::null(),
        p_application_name: c"omasium-gpu-probe".as_ptr(),
        application_version: 1,
        p_engine_name: c"omasium".as_ptr(),
        engine_version: 1,
        api_version: VK_API_VERSION_1_0,
    };
    let create_info = VkInstanceCreateInfo {
        s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        p_next: ptr::null(),
        flags: 0,
        p_application_info: &app_info,
        enabled_layer_count: 0,
        pp_enabled_layer_names: ptr::null(),
        enabled_extension_count: 0,
        pp_enabled_extension_names: ptr::null(),
    };

    let mut instance: *mut c_void = ptr::null_mut();
    // SAFETY: valid Vulkan 1.0 create info and output pointer.
    let rc = unsafe { create_instance(&create_info, ptr::null(), &mut instance) };
    if rc != VK_SUCCESS || instance.is_null() {
        return (true, Vec::new());
    }

    let Some(raw_destroy) = (unsafe { get_proc(instance, c"vkDestroyInstance".as_ptr()) }) else {
        return (true, Vec::new());
    };
    // SAFETY: `vkDestroyInstance` matches Vulkan 1.0 C ABI.
    let destroy_instance: PfnDestroyInstance = unsafe { std::mem::transmute(raw_destroy) };
    let _instance_guard = InstanceGuard {
        instance,
        destroy: destroy_instance,
    };

    let (Some(raw_enum), Some(raw_props)) = (
        unsafe { get_proc(instance, c"vkEnumeratePhysicalDevices".as_ptr()) },
        unsafe { get_proc(instance, c"vkGetPhysicalDeviceProperties".as_ptr()) },
    ) else {
        return (true, Vec::new());
    };
    // SAFETY: both pointers resolved from the active Vulkan instance.
    let enum_devices: PfnEnumeratePhysicalDevices = unsafe { std::mem::transmute(raw_enum) };
    let get_props: PfnGetPhysicalDeviceProperties = unsafe { std::mem::transmute(raw_props) };

    let mut count = 0u32;
    let rc = unsafe { enum_devices(instance, &mut count, ptr::null_mut()) };
    if (rc != VK_SUCCESS && rc != VK_INCOMPLETE) || count == 0 {
        return (true, Vec::new());
    }

    let capped = (count as usize).min(32);
    let mut mut_count = capped as u32;
    let mut handles = vec![ptr::null_mut(); capped];
    let rc = unsafe { enum_devices(instance, &mut mut_count, handles.as_mut_ptr()) };
    if rc != VK_SUCCESS && rc != VK_INCOMPLETE {
        return (true, Vec::new());
    }
    handles.truncate((mut_count as usize).min(capped));

    let mut devices = Vec::with_capacity(handles.len());
    for pdev in handles {
        if pdev.is_null() {
            continue;
        }
        let mut props = std::mem::MaybeUninit::<VkPhysicalDevicePropertiesBuf>::zeroed();
        // SAFETY: `props` is large enough for `VkPhysicalDeviceProperties` and zero-initialized.
        unsafe {
            get_props(pdev, props.as_mut_ptr());
        }
        // SAFETY: `vkGetPhysicalDeviceProperties` initialized the prefix fields.
        let props = unsafe { props.assume_init() };
        let mut name_buf = props.device_name;
        // Ensure NUL termination even on a misbehaving ICD.
        name_buf[255] = 0;
        let name = unsafe { CStr::from_ptr(name_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        let device_kind = VulkanDeviceKind::from_raw(props.device_type);
        let is_software_icd = is_software_icd_name(&name);
        devices.push(ProbedVulkanDevice {
            name,
            vendor_id: props.vendor_id,
            device_id: props.device_id,
            api_version: props.api_version,
            device_kind,
            is_software_icd,
        });
    }

    (true, devices)
}

#[cfg(not(target_os = "linux"))]
fn dlopen_probe_vulkan_devices() -> (bool, Vec<ProbedVulkanDevice>) {
    (false, Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, kind: VulkanDeviceKind) -> ProbedVulkanDevice {
        ProbedVulkanDevice {
            name: name.into(),
            vendor_id: 0x106b,
            device_id: 0x0001,
            api_version: 1 << 22,
            device_kind: kind,
            is_software_icd: is_software_icd_name(name),
        }
    }

    fn wayland_env() -> GpuProbeEnv {
        GpuProbeEnv {
            wayland_display: true,
            ..Default::default()
        }
    }

    #[test]
    fn selects_angle_vulkan_for_real_hardware_gpu() {
        let report = decide_linux_gpu_backend(
            true,
            vec![
                device("llvmpipe (LLVM 19.1.7, 128 bits)", VulkanDeviceKind::Cpu),
                device("Apple M1 Pro (G13S C0)", VulkanDeviceKind::IntegratedGpu),
            ],
            &wayland_env(),
        );
        assert_eq!(report.backend, LinuxCefGpuBackend::AngleVulkan);
        assert_eq!(
            report.hardware_vulkan_device.as_deref(),
            Some("Apple M1 Pro (G13S C0)")
        );
        assert!(report.cef_switches.is_empty());
    }

    #[test]
    fn rejects_software_virtual_and_other_vulkan_icds_to_angle_gl() {
        let report = decide_linux_gpu_backend(
            true,
            vec![
                device("llvmpipe (LLVM 19)", VulkanDeviceKind::Cpu),
                device(
                    "SwiftShader Device (Subzero)",
                    VulkanDeviceKind::IntegratedGpu,
                ),
                device("Virtio-GPU Venus", VulkanDeviceKind::VirtualGpu),
                device(
                    "Microsoft Direct3D12 (Dozen)",
                    VulkanDeviceKind::DiscreteGpu,
                ),
                device("Mystery Other", VulkanDeviceKind::Other),
            ],
            &wayland_env(),
        );
        assert_eq!(report.backend, LinuxCefGpuBackend::AngleGl);
        assert!(report.hardware_vulkan_device.is_none());
        assert_eq!(
            report.cef_switches,
            vec![
                ("use-gl".into(), Some("angle".into())),
                ("use-angle".into(), Some("gl".into())),
            ]
        );
    }

    #[test]
    fn wsl_and_libgl_always_software_select_software_compositing() {
        let wsl_env = GpuProbeEnv {
            is_wsl: true,
            wayland_display: true,
            ..Default::default()
        };
        let wsl = decide_linux_gpu_backend(
            true,
            vec![device("NVIDIA RTX 4090", VulkanDeviceKind::DiscreteGpu)],
            &wsl_env,
        );
        assert_eq!(wsl.backend, LinuxCefGpuBackend::SoftwareCompositing);
        assert!(wsl.is_wsl);
        assert_eq!(
            wsl.cef_switches,
            vec![
                ("disable-gpu".into(), None),
                ("disable-gpu-compositing".into(), None),
            ]
        );

        let sw_env = GpuProbeEnv {
            libgl_always_software: true,
            wayland_display: true,
            ..Default::default()
        };
        let sw = decide_linux_gpu_backend(
            true,
            vec![device("AMD Radeon RX 7900", VulkanDeviceKind::DiscreteGpu)],
            &sw_env,
        );
        assert_eq!(sw.backend, LinuxCefGpuBackend::SoftwareCompositing);
        assert!(sw.libgl_always_software);
    }

    #[test]
    fn explicit_env_override_honors_all_modes() {
        let make = |val: &str| GpuProbeEnv {
            override_backend: Some(val.into()),
            wayland_display: true,
            ..Default::default()
        };
        assert_eq!(
            decide_linux_gpu_backend(false, Vec::new(), &make("vulkan")).backend,
            LinuxCefGpuBackend::AngleVulkan
        );
        assert_eq!(
            decide_linux_gpu_backend(true, Vec::new(), &make("angle-gl")).backend,
            LinuxCefGpuBackend::AngleGl
        );
        assert_eq!(
            decide_linux_gpu_backend(true, Vec::new(), &make("software")).backend,
            LinuxCefGpuBackend::SoftwareCompositing
        );
        let swift = decide_linux_gpu_backend(true, Vec::new(), &make("swiftshader"));
        assert_eq!(swift.backend, LinuxCefGpuBackend::ExplicitSwiftShader);
        assert!(
            swift
                .cef_switches
                .iter()
                .any(|(k, _)| k == "enable-unsafe-swiftshader")
        );
    }

    #[test]
    fn missing_loader_without_display_falls_back_to_software_compositing() {
        let report = decide_linux_gpu_backend(false, Vec::new(), &GpuProbeEnv::default());
        assert_eq!(report.backend, LinuxCefGpuBackend::SoftwareCompositing);
        assert!(!report.loader_available);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_dlopen_vulkan_probe_completes_without_crashing() {
        let report = probe_linux_gpu_backend();
        assert!(!report.reason.is_empty());
    }
}
