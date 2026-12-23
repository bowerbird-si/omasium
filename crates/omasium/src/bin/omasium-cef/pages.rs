//! Serve the embedded fixtures under real, distinct main-frame origins.
use cef::*;
use omasium::Route;
use omasium::gpu_probe::{LinuxCefGpuBackend, probe_linux_gpu_backend};
use std::sync::{Arc, Mutex};

/// Default bounded Chromium GPU & renderer memory limits tuned for 16 GiB Linux hosts.
const DEFAULT_GPU_PROGRAM_CACHE_KB: &str = "8192";
const DEFAULT_MAX_WEBGL_CONTEXTS: &str = "8";
const DEFAULT_RENDERER_PROCESS_LIMIT: &str = "8";

/// Build the merged `--enable-features` value, GPU/renderer memory caps, and optional
/// dark-mode startup flag without overwriting explicit user/env overrides.
pub fn compute_command_line_policy(
    existing_features: &str,
    initial_dark: bool,
    gpu_cache_kb: Option<&str>,
    max_webgl: Option<&str>,
    renderer_limit: Option<&str>,
) -> (String, bool, Vec<(&'static str, String)>) {
    let mut features: Vec<String> = existing_features
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if !features.iter().any(|f| f == "OverlayScrollbar") {
        features.push("OverlayScrollbar".to_owned());
    }
    if initial_dark && !features.iter().any(|f| f == "WebUIDarkMode") {
        features.push("WebUIDarkMode".to_owned());
    }

    let sanitize_num = |raw: Option<&str>, fallback: &str| -> String {
        raw.map(str::trim)
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or(fallback)
            .to_owned()
    };

    let caps = vec![
        (
            "gpu-program-cache-size-kb",
            sanitize_num(gpu_cache_kb, DEFAULT_GPU_PROGRAM_CACHE_KB),
        ),
        (
            "max-active-webgl-contexts",
            sanitize_num(max_webgl, DEFAULT_MAX_WEBGL_CONTEXTS),
        ),
        (
            "renderer-process-limit",
            sanitize_num(renderer_limit, DEFAULT_RENDERER_PROCESS_LIMIT),
        ),
    ];

    (features.join(","), initial_dark, caps)
}

wrap_app! {
    pub struct LocalApp;
    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            if let Some(cmd) = command_line {
                let is_browser_process = process_type
                    .map(|p| p.to_string())
                    .is_none_or(|s| s.is_empty());
                if is_browser_process
                    && cmd.has_switch(Some(&"disable-gpu".into())) == 0
                    && cmd.has_switch(Some(&"use-angle".into())) == 0
                    && cmd.has_switch(Some(&"use-gl".into())) == 0
                {
                    let probe = probe_linux_gpu_backend();
                    if probe.backend != LinuxCefGpuBackend::AngleVulkan
                        || std::env::var_os("OMASIUM_GPU_TRACE").is_some()
                    {
                        eprintln!(
                            "omasium-gpu-probe: backend={:?} ({})",
                            probe.backend, probe.reason
                        );
                    }
                    for (switch_name, value) in probe.cef_switches {
                        if cmd.has_switch(Some(&switch_name.as_str().into())) == 0 {
                            if let Some(val) = value {
                                cmd.append_switch_with_value(
                                    Some(&switch_name.as_str().into()),
                                    Some(&val.as_str().into()),
                                );
                            } else {
                                cmd.append_switch(Some(&switch_name.as_str().into()));
                            }
                        }
                    }
                }

                let current = CefString::from(&cmd.switch_value(Some(&"enable-features".into())))
                    .to_string();
                let initial_dark = std::env::var("OMASIUM_INITIAL_DARK_MODE")
                    .ok()
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                let gpu_cache_env = std::env::var("OMASIUM_GPU_PROGRAM_CACHE_KB").ok();
                let webgl_env = std::env::var("OMASIUM_MAX_WEBGL_CONTEXTS").ok();
                let renderer_env = std::env::var("OMASIUM_RENDERER_PROCESS_LIMIT").ok();

                let (merged_features, force_dark, caps) = compute_command_line_policy(
                    &current,
                    initial_dark,
                    gpu_cache_env.as_deref(),
                    webgl_env.as_deref(),
                    renderer_env.as_deref(),
                );
                if merged_features != current.trim() {
                    cmd.append_switch_with_value(
                        Some(&"enable-features".into()),
                        Some(&merged_features.as_str().into()),
                    );
                }
                if force_dark && cmd.has_switch(Some(&"force-dark-mode".into())) == 0 {
                    cmd.append_switch(Some(&"force-dark-mode".into()));
                }
                for (switch_name, value) in caps {
                    if cmd.has_switch(Some(&switch_name.into())) == 0 {
                        cmd.append_switch_with_value(
                            Some(&switch_name.into()),
                            Some(&value.as_str().into()),
                        );
                    }
                }
            }
        }

        fn on_register_custom_schemes(&self, registrar: Option<&mut SchemeRegistrar>) {
            if let Some(registrar) = registrar {
                let standard: sys::cef_scheme_options_t = SchemeOptions::STANDARD.into();
                registrar.add_custom_scheme(Some(&"omasium".into()), standard as i32);
            }
        }
    }
}

pub fn register() -> bool {
    register_scheme_handler_factory(Some(&"omasium".into()), None, Some(&mut Pages::new())) == 1
}

pub fn route(request: &Request) -> Option<Route> {
    Route::resolve(&CefString::from(&request.url()).to_string())
}

wrap_scheme_handler_factory! {
    struct Pages;
    impl SchemeHandlerFactory {
        fn create(&self, _browser: Option<&mut Browser>, _frame: Option<&mut Frame>,
            _scheme: Option<&CefString>, request: Option<&mut Request>) -> Option<ResourceHandler> {
            let bytes: &'static [u8] = match route(request?)? {
                Route::Journal => include_bytes!("../../../../../fixtures/journal.html"),
                Route::Draft => include_bytes!("../../../../../fixtures/draft.html"),
                Route::Geometry => include_bytes!("../../../../../fixtures/geometry.html"),
                Route::Controls => include_bytes!("../../../../../fixtures/controls.html"),
                Route::Web(_) => return None,
            };
            Some(Document::new(Arc::new(Mutex::new(bytes))))
        }
    }
}

wrap_resource_handler! {
    struct Document { remaining: Arc<Mutex<&'static [u8]>> }
    impl ResourceHandler {
        fn open(&self, _unused: Option<&mut Request>, handle: Option<&mut i32>, _callback: Option<&mut Callback>) -> i32 {
            if let Some(handle) = handle { *handle = 1; }
            1
        }
        fn response_headers(&self, response: Option<&mut Response>, len: Option<&mut i64>,
            _unused: Option<&mut CefString>) {
            if let Some(response) = response {
                response.set_status(200);
                response.set_mime_type(Some(&"text/html".into()));
                response.set_charset(Some(&"utf-8".into()));
            }
            if let Some(len) = len { *len = self.remaining.lock().unwrap().len() as i64; }
        }
        fn read(&self, out: *mut u8, capacity: i32, read: Option<&mut i32>,
            _unused: Option<&mut ResourceReadCallback>) -> i32 {
            let Some(read) = read else { return 0 };
            *read = 0;
            let mut remaining = self.remaining.lock().unwrap();
            let count = remaining.len().min(capacity.max(0) as usize);
            if count == 0 || out.is_null() { return 0; }
            // SAFETY: CEF provides capacity writable bytes for this call. The
            // source is static, separate and at least count bytes long.
            unsafe { std::ptr::copy_nonoverlapping(remaining.as_ptr(), out, count); }
            *remaining = &remaining[count..];
            *read = count as i32;
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_policy_applies_memory_caps_and_optional_dark_mode() {
        let (features, dark, caps) =
            compute_command_line_policy("OverlayScrollbar", true, None, None, None);
        assert_eq!(features, "OverlayScrollbar,WebUIDarkMode");
        assert!(dark);
        assert_eq!(
            caps,
            vec![
                ("gpu-program-cache-size-kb", "8192".to_owned()),
                ("max-active-webgl-contexts", "8".to_owned()),
                ("renderer-process-limit", "8".to_owned()),
            ]
        );

        let (light_features, light_dark, custom_caps) =
            compute_command_line_policy("", false, Some("4096"), Some("4"), Some("invalid"));
        assert_eq!(light_features, "OverlayScrollbar");
        assert!(!light_dark);
        assert_eq!(
            custom_caps,
            vec![
                ("gpu-program-cache-size-kb", "4096".to_owned()),
                ("max-active-webgl-contexts", "4".to_owned()),
                ("renderer-process-limit", "8".to_owned()),
            ]
        );
    }
}
