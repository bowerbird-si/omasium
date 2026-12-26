//! Private one-tab transport between the two executables. Each new helper gets
//! a fresh socket, so a document number is meaningful only on that socket.
pub mod accessibility;
pub mod diagnostics;
pub mod frame_channel;
pub mod frame_protocol;
pub mod geometry;
#[cfg(target_os = "linux")]
pub mod gpu;
pub mod gpu_probe;
pub mod gpu_surface;
pub mod pointer;
pub mod ram_telemetry;
pub mod site_styles;
pub mod slot_pool;
pub mod surface_check;
pub mod text_input;

use accessibility::{A11yActionOutcome, A11yActionRequest, A11yLocationChange, A11yTreeDelta};
use geometry::LogicalRect;
use pointer::{CursorKind, PointerAction};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::io::{self, Read, Write};
use std::time::Duration;

pub use text_input::{
    CompositionRangeSnapshot, EditCommand, ImeCommand, KeyInput, SelectionSnapshot, TextDrag,
    TextInputModeState,
};

/// Explicit presentation mode for a browser view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenderMode {
    /// Software BGRA `RenderImage` path (selectable for diagnosis and safe
    /// fallback when explicitly chosen).
    #[default]
    Software,
    /// Accelerated single-plane DMA-BUF GPU surface path over the private
    /// `SCM_RIGHTS` frame channel. Never silently masks failure with CPU pixels.
    Accelerated,
}

/// Environment variable passing an inherited `SOCK_SEQPACKET` frame channel fd
/// from the GPUI process to the helper process in accelerated mode.
pub const FRAME_SOCKET_FD_ENV: &str = "OMASIUM_FRAME_SOCKET_FD";

/// Environment variable passing the consumer's session identifier for the
/// private frame channel.
pub const FRAME_SESSION_ID_ENV: &str = "OMASIUM_FRAME_SESSION_ID";

/// Environment variable passing the initial target frame rate (Hz) to the CEF
/// helper process so off-screen rendering matches the active display refresh.
pub const FRAME_RATE_ENV: &str = "OMASIUM_FRAME_RATE";

/// Opt-out environment variable to keep Intel Gen12+ CCS compression modifiers
/// enabled when spawning the Wayland CEF helper (for re-testing upstream fixes).
pub const KEEP_INTEL_CCS_ENV: &str = "OMASIUM_KEEP_INTEL_CCS";

/// Returns `true` when Linux sysfs (`/sys/class/drm`) reports an Intel GPU (`0x8086`).
pub fn has_intel_drm_gpu() -> bool {
    has_intel_drm_gpu_in(std::path::Path::new("/sys/class/drm"))
}

fn has_intel_drm_gpu_in(drm_root: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(drm_root) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !(name.starts_with("card") || name.starts_with("renderD")) {
            continue;
        }
        if let Ok(vendor) = std::fs::read_to_string(entry.path().join("device/vendor"))
            && vendor.trim().eq_ignore_ascii_case("0x8086")
        {
            return true;
        }
    }
    false
}

/// Append `noccs` to a comma-separated `INTEL_DEBUG` value if not already present.
pub fn intel_debug_with_noccs(existing: Option<&str>) -> String {
    let mut tokens: Vec<&str> = existing
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect();
    if !tokens
        .iter()
        .any(|token| token.eq_ignore_ascii_case("noccs"))
    {
        tokens.push("noccs");
    }
    tokens.join(",")
}

/// Pure policy check deciding the `INTEL_DEBUG` override for a Wayland CEF helper.
pub fn wayland_cef_intel_debug_override(
    has_intel_gpu: bool,
    keep_intel_ccs: Option<&str>,
    existing_intel_debug: Option<&str>,
) -> Option<String> {
    if !has_intel_gpu {
        return None;
    }
    if keep_intel_ccs.is_some_and(|v| {
        let trimmed = v.trim();
        !trimmed.is_empty() && trimmed != "0"
    }) {
        return None;
    }
    Some(intel_debug_with_noccs(existing_intel_debug))
}

/// Configure `INTEL_DEBUG=noccs` on a Wayland `omasium-cef` child `Command` when
/// running on an Intel GPU, unless opted out via [`KEEP_INTEL_CCS_ENV`].
///
/// On Intel Gen12+ (Tiger Lake / Iris Xe and newer) with Mesa `iris` under
/// Wayland compositors advertising multi-plane CCS modifiers via
/// `zwp_linux_dmabuf_v1`, Chromium/CEF off-screen `FrameSinkVideoCapturerImpl`
/// fails single-plane `BGRA_8888` DMA-BUF allocation with OOM. Disabling CCS
/// in the CEF subprocess lets GBM allocate single-plane tiled DMA-BUFs (such as
/// `I915_FORMAT_MOD_Y_TILED`) that GPUI Vulkan imports zero-copy.
pub fn apply_wayland_cef_gpu_env(command: &mut std::process::Command) {
    let keep_ccs = std::env::var(KEEP_INTEL_CCS_ENV).ok();
    let existing = std::env::var("INTEL_DEBUG").ok();
    if let Some(value) = wayland_cef_intel_debug_override(
        has_intel_drm_gpu(),
        keep_ccs.as_deref(),
        existing.as_deref(),
    ) {
        command.env("INTEL_DEBUG", value);
    }
}

/// Fallback off-screen frame rate when display refresh cadence is unavailable.
pub const DEFAULT_FRAME_RATE: u32 = 60;

/// Upper bound on requested off-screen frame rate (Hz).
pub const MAX_FRAME_RATE: u32 = 240;

/// Derive a clamped target CEF frame rate (30..=240 Hz) from a display refresh
/// interval, falling back to [`DEFAULT_FRAME_RATE`] when unknown.
pub fn frame_rate_from_interval(interval: Option<Duration>) -> u32 {
    let Some(interval) = interval else {
        return DEFAULT_FRAME_RATE;
    };
    let secs = interval.as_secs_f64();
    if !secs.is_finite() || secs <= 0.0 {
        return DEFAULT_FRAME_RATE;
    }
    let hz = (1.0 / secs).round();
    if !hz.is_finite() {
        return DEFAULT_FRAME_RATE;
    }
    (hz as u32).clamp(30, MAX_FRAME_RATE)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Route {
    Journal,
    Draft,
    Geometry,
    Controls,
    Web(String),
}

impl Route {
    pub fn url(&self) -> &str {
        match self {
            Self::Journal => "omasium://journal/",
            Self::Draft => "omasium://draft/",
            Self::Geometry => "omasium://geometry/",
            Self::Controls => "omasium://controls/",
            Self::Web(url) => url.as_str(),
        }
    }

    pub fn is_local(&self) -> bool {
        !matches!(self, Self::Web(_))
    }

    /// Resolve only the compiled local `omasium://` fixture documents.
    pub fn resolve(url: &str) -> Option<Self> {
        [Self::Journal, Self::Draft, Self::Geometry, Self::Controls]
            .into_iter()
            .find(|r| r.url() == url)
    }

    /// Resolve any navigable main-frame URL: compiled local `omasium://`
    /// fixtures, validated `http://` / `https://` web URLs, or
    /// `view-source:http(s)://...` page source URLs.
    pub fn resolve_navigable(url: &str) -> Option<Self> {
        if let Some(local) = Self::resolve(url) {
            return Some(local);
        }
        if is_valid_http_url(url) {
            return Some(Self::Web(url.to_owned()));
        }
        if let Some(inner) = url.strip_prefix("view-source:")
            && is_valid_http_url(inner)
        {
            return Some(Self::Web(url.to_owned()));
        }
        None
    }

    /// Parse user address bar or CLI input into a navigable [`Route`]:
    /// - compiled `omasium://` local pages (with or without trailing `/`)
    /// - explicit `http://` / `https://` URLs
    /// - bare hostnames / domains (`google.com`, `localhost:3000`)
    /// - search queries via the default search template
    ///
    /// Rejects empty strings, control characters, unknown `omasium://` paths,
    /// and non-HTTP schemes (`file://`, `javascript:`, `data:`, etc.).
    pub fn from_address_input(input: &str) -> Option<Self> {
        Self::from_input_with_search(input, "https://duckduckgo.com/?q={query}")
    }

    pub fn from_input_with_search(input: &str, template: &str) -> Option<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
            return None;
        }
        for local in [Self::Journal, Self::Draft, Self::Geometry, Self::Controls] {
            let url = local.url();
            if trimmed == url || url.strip_suffix('/') == Some(trimmed) {
                return Some(local);
            }
        }
        if let Some(scheme) = extract_explicit_scheme(trimmed) {
            let lower = scheme.to_ascii_lowercase();
            if lower == "http" || lower == "https" {
                let rest = &trimmed[scheme.len()..];
                let normalized = format!("{lower}{rest}");
                return is_valid_http_url(&normalized).then_some(Self::Web(normalized));
            }
            if lower == "view-source" {
                let inner = trimmed[scheme.len() + 1..].trim();
                if let Some(inner_scheme) = extract_explicit_scheme(inner) {
                    let inner_lower = inner_scheme.to_ascii_lowercase();
                    if inner_lower == "http" || inner_lower == "https" {
                        let inner_norm = format!("{inner_lower}{}", &inner[inner_scheme.len()..]);
                        if is_valid_http_url(&inner_norm) {
                            return Some(Self::Web(format!("view-source:{inner_norm}")));
                        }
                    }
                }
            }
            return None;
        }
        if !trimmed.chars().any(char::is_whitespace) {
            if is_local_host_candidate(trimmed) {
                let candidate = format!("http://{trimmed}");
                if is_valid_http_url(&candidate) {
                    return Some(Self::Web(candidate));
                }
            }
            if looks_like_domain(trimmed) {
                let candidate = format!("https://{trimmed}");
                if is_valid_http_url(&candidate) {
                    return Some(Self::Web(candidate));
                }
            }
        }
        Some(Self::search(trimmed, template))
    }

    pub fn search(input: &str, template: &str) -> Self {
        let text = input.trim();
        let (engine, query) = if let Some(literal) = text.strip_prefix('?') {
            (template, literal.trim_start())
        } else if let Some((bang, rest)) = text.split_once(char::is_whitespace) {
            match bang {
                "!gh" => ("https://github.com/search?q={query}", rest.trim_start()),
                "!mdn" => (
                    "https://developer.mozilla.org/en-US/search?q={query}",
                    rest.trim_start(),
                ),
                "!arch" => (
                    "https://wiki.archlinux.org/index.php?search={query}",
                    rest.trim_start(),
                ),
                _ => (template, text),
            }
        } else {
            (template, text)
        };
        let encoded = percent_encode_query(query);
        let url = engine.trim().replace("{query}", &encoded);
        if engine.contains("{query}") && is_valid_http_url(&url) {
            Self::Web(url)
        } else {
            Self::Web(format!("https://duckduckgo.com/?q={encoded}"))
        }
    }
}

fn extract_explicit_scheme(input: &str) -> Option<&str> {
    let colon = input.find(':')?;
    if colon == 0 {
        return None;
    }
    let prefix = &input[..colon];
    let after = &input[colon + 1..];
    let valid_scheme = prefix.as_bytes()[0].is_ascii_alphabetic()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    if !valid_scheme {
        return None;
    }
    // Distinguish `host:port` (e.g. `localhost:3000`, `example.com:8080/x`) from
    // `scheme:` (`https://...`, `file:///...`, `javascript:...`, `data:...`).
    if !after.starts_with("//") {
        let port_end = after.find(['/', '?', '#']).unwrap_or(after.len());
        let port_part = &after[..port_end];
        if !port_part.is_empty() && port_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    Some(prefix)
}

pub fn is_valid_http_url(url: &str) -> bool {
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if let Some(r) = url.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return false;
    }
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return false;
    }
    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return false;
        };
        if ipv6.is_empty() {
            return false;
        }
        return tail.is_empty()
            || tail
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (host_port, None),
    };
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return false;
    }
    if let Some(port) = port
        && (port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err())
    {
        return false;
    }
    true
}

/// Extract a canonical lowercase `scheme://host[:port]` origin from a validated
/// `http://` or `https://` URL.
#[must_use]
pub fn origin_from_http_url(url: &str) -> Option<String> {
    if !is_valid_http_url(url) {
        return None;
    }
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else {
        ("http", url.strip_prefix("http://")?)
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{}", host_port.to_ascii_lowercase()))
}

/// Maximum byte length accepted for an external protocol URI forwarded to a
/// desktop application handler (large enough for OAuth tokens/JWTs).
pub const MAX_EXTERNAL_PROTOCOL_URL_BYTES: usize = 32 * 1024;

/// Extract the lowercase RFC 3986 URI scheme when `url` is a candidate external
/// application deep link (e.g. `claude://...`, `vscode://...`, `slack://...`,
/// `mailto:...`).
///
/// Rejects built-in browser/web schemes (`http`, `https`, `about`, `blob`,
/// `data`, `javascript`, `view-source`, `chrome*`, `devtools`, `omasium`, `ws`,
/// `wss`, `ftp`) and dangerous local/shell schemes (`file`, `filesystem`,
/// `vbscript`, `search`, `search-ms`, `ms-msdt`, `shell`, `rlogin`), as well as
/// control characters, whitespace, or oversized payloads.
#[must_use]
pub fn extract_external_protocol_scheme(url: &str) -> Option<String> {
    if url.is_empty()
        || url.len() > MAX_EXTERNAL_PROTOCOL_URL_BYTES
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let raw_scheme = extract_explicit_scheme(url)?;
    if raw_scheme.len() > 64 {
        return None;
    }
    let body = url.get(raw_scheme.len() + 1..)?;
    if body.is_empty() {
        return None;
    }
    let scheme = raw_scheme.to_ascii_lowercase();
    if matches!(
        scheme.as_str(),
        "http"
            | "https"
            | "ws"
            | "wss"
            | "ftp"
            | "ftps"
            | "file"
            | "filesystem"
            | "about"
            | "blob"
            | "data"
            | "javascript"
            | "vbscript"
            | "view-source"
            | "chrome"
            | "chrome-extension"
            | "chrome-devtools"
            | "chrome-search"
            | "chrome-untrusted"
            | "devtools"
            | "omasium"
            | "search"
            | "search-ms"
            | "ms-msdt"
            | "shell"
            | "rlogin"
    ) {
        return None;
    }
    Some(scheme)
}

fn is_local_host_candidate(input: &str) -> bool {
    let authority_end = input.find(['/', '?', '#']).unwrap_or(input.len());
    let authority = &input[..authority_end];
    let lower = authority.to_ascii_lowercase();
    lower == "localhost"
        || lower.starts_with("localhost:")
        || lower == "127.0.0.1"
        || lower.starts_with("127.0.0.1:")
        || lower == "[::1]"
        || lower.starts_with("[::1]:")
}

fn looks_like_domain(input: &str) -> bool {
    let authority_end = input.find(['/', '?', '#']).unwrap_or(input.len());
    let authority = &input[..authority_end];
    let host = authority
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(authority);
    let Some((left, right)) = host.rsplit_once('.') else {
        return false;
    };
    !left.is_empty()
        && !right.is_empty()
        && !host.starts_with('.')
        && !host.contains("..")
        && (right.bytes().all(|b| b.is_ascii_alphabetic())
            || host.split('.').all(|part| part.parse::<u8>().is_ok()))
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for &byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

/// Measured GPUI page bounds in logical window coordinates (DIPs).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl PageBounds {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(self) -> f32 {
        self.y + self.height
    }

    pub fn is_empty(self) -> bool {
        !self.width.is_finite()
            || !self.height.is_finite()
            || self.width <= 0.0
            || self.height <= 0.0
    }
}

/// How CEF's painted pixel extent relates to the requested layout scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScaleMode {
    /// Pixel extent matches the requested logical view scaled by `scale`.
    Exact,
    /// Scale negotiation did not yield scaled pixels; CEF painted logical 1×
    /// pixels instead. Retained as a usable software fallback and flagged in
    /// diagnostics.
    FallbackLogical,
}

/// Sanitize an output scale factor into a finite positive range.
pub fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.25, 16.0)
    } else {
        1.0
    }
}

/// Snap a logical coordinate edge to a physical device pixel boundary using
/// GPUI's half-toward-zero rounding so adjacent browser chrome and the page
/// slot meet cleanly without seams or overlap at fractional scales.
pub fn snap_edge(logical: f32, scale: f32) -> i32 {
    let scaled = logical * sanitize_scale(scale);
    if !scaled.is_finite() {
        return 0;
    }
    ((scaled.abs() - 0.5).ceil().copysign(scaled)) as i32
}

/// Expected CEF framebuffer pixel extent for a logical DIP view size at
/// `scale`, matching Chromium's `gfx::ScaleToCeiledSize`.
pub fn expected_pixels(logical_width: i32, logical_height: i32, scale: f32) -> (u32, u32) {
    let scale = sanitize_scale(scale);
    let width = ((logical_width.max(1) as f32) * scale).ceil().max(1.0) as u32;
    let height = ((logical_height.max(1) as f32) * scale).ceil().max(1.0) as u32;
    (width, height)
}

/// Smallest positive integer logical DIP extent whose CEF pixel output
/// (`ceil(logical * scale)`) covers `device_pixels`.
fn logical_extent_for_pixels(device_pixels: u32, scale: f32) -> i32 {
    let target = device_pixels.max(1);
    let mut logical = ((target as f32) / scale).floor().max(1.0) as i32;
    while ((logical as f32) * scale).ceil() < target as f32 {
        logical += 1;
    }
    logical
}

/// Convert a linear page zoom factor (e.g. `1.0` = 100%, `1.25` = 125%) to
/// Chromium/CEF's logarithmic zoom level (`1.2^level == factor`).
pub fn zoom_level_for_factor(factor: f64) -> f64 {
    if !factor.is_finite() || factor <= 0.0 {
        return 0.0;
    }
    factor.clamp(0.25, 5.0).ln() / 1.2_f64.ln()
}

/// Convert a Chromium/CEF zoom level back to a linear page zoom factor.
pub fn zoom_factor_for_level(level: f64) -> f64 {
    if !level.is_finite() {
        return 1.0;
    }
    1.2_f64.powf(level.clamp(-8.0, 9.0))
}

/// Single authoritative snapshot of page geometry and output scale.
///
/// Shared across the GPUI surface, transport protocol and CEF helper so
/// hit-testing, paint clipping and Chromium's `GetViewRect`/`GetScreenInfo`
/// agree on one monotonically increasing revision.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageLayout {
    /// Monotonically increasing geometry revision (starts at 1).
    pub revision: u64,
    /// Measured GPUI page bounds in logical window coordinates.
    pub measured: PageBounds,
    /// Outer-edge-snapped page bounds in logical window coordinates.
    pub snapped: PageBounds,
    /// Output scale factor (device pixels per logical DIP).
    pub scale: f32,
    /// Logical view width sent to CEF `GetViewRect` (DIPs, >= 1).
    pub logical_width: i32,
    /// Logical view height sent to CEF `GetViewRect` (DIPs, >= 1).
    pub logical_height: i32,
    /// Expected CEF pixel width (`ScaleToCeiledSize`).
    pub expected_width: u32,
    /// Expected CEF pixel height (`ScaleToCeiledSize`).
    pub expected_height: u32,
    /// Outer-edge-snapped GPUI slot width in device pixels.
    pub slot_pixel_width: u32,
    /// Outer-edge-snapped GPUI slot height in device pixels.
    pub slot_pixel_height: u32,
}

impl PageLayout {
    /// Construct a layout snapshot from measured GPUI bounds and output scale.
    pub fn new(revision: u64, measured: PageBounds, scale: f32) -> Self {
        let scale = sanitize_scale(scale);
        let left = if measured.x.is_finite() {
            measured.x.max(0.0)
        } else {
            0.0
        };
        let top = if measured.y.is_finite() {
            measured.y.max(0.0)
        } else {
            0.0
        };
        let width = if measured.width.is_finite() {
            measured.width.max(1.0)
        } else {
            1.0
        };
        let height = if measured.height.is_finite() {
            measured.height.max(1.0)
        } else {
            1.0
        };
        let left_px = snap_edge(left, scale).max(0);
        let top_px = snap_edge(top, scale).max(0);
        let right_px = snap_edge(left + width, scale).max(left_px + 1);
        let bottom_px = snap_edge(top + height, scale).max(top_px + 1);
        let slot_pixel_width = (right_px - left_px) as u32;
        let slot_pixel_height = (bottom_px - top_px) as u32;
        let snapped = PageBounds::new(
            left_px as f32 / scale,
            top_px as f32 / scale,
            slot_pixel_width as f32 / scale,
            slot_pixel_height as f32 / scale,
        );
        let logical_width = logical_extent_for_pixels(slot_pixel_width, scale);
        let logical_height = logical_extent_for_pixels(slot_pixel_height, scale);
        let (expected_width, expected_height) =
            expected_pixels(logical_width, logical_height, scale);
        Self {
            revision: revision.max(1),
            measured: PageBounds::new(left, top, width, height),
            snapped,
            scale,
            logical_width,
            logical_height,
            expected_width,
            expected_height,
            slot_pixel_width,
            slot_pixel_height,
        }
    }

    /// Construct a layout snapshot with origin `(0, 0)` and exact integer
    /// logical view dimensions, useful for initial layouts and tests.
    pub fn from_view(revision: u64, width: i32, height: i32, scale: f32) -> Self {
        let scale = sanitize_scale(scale);
        let logical_width = width.max(1);
        let logical_height = height.max(1);
        let (expected_width, expected_height) =
            expected_pixels(logical_width, logical_height, scale);
        let bounds = PageBounds::new(0.0, 0.0, logical_width as f32, logical_height as f32);
        Self {
            revision: revision.max(1),
            measured: bounds,
            snapped: bounds,
            scale,
            logical_width,
            logical_height,
            expected_width,
            expected_height,
            slot_pixel_width: expected_width,
            slot_pixel_height: expected_height,
        }
    }

    /// True if two layouts agree on every snapped edge, output scale, logical
    /// CEF view and pixel extent (ignoring revision numbers).
    pub fn same_geometry(&self, other: &Self) -> bool {
        self.snapped.x.to_bits() == other.snapped.x.to_bits()
            && self.snapped.y.to_bits() == other.snapped.y.to_bits()
            && self.snapped.width.to_bits() == other.snapped.width.to_bits()
            && self.snapped.height.to_bits() == other.snapped.height.to_bits()
            && self.scale.to_bits() == other.scale.to_bits()
            && self.logical_width == other.logical_width
            && self.logical_height == other.logical_height
            && self.expected_width == other.expected_width
            && self.expected_height == other.expected_height
            && self.slot_pixel_width == other.slot_pixel_width
            && self.slot_pixel_height == other.slot_pixel_height
    }

    /// Advance the geometry revision when measured bounds or output scale
    /// change. Returns `None` if the effective geometry is unchanged.
    pub fn next(&self, measured: PageBounds, scale: f32) -> Option<Self> {
        let candidate = Self::new(self.revision.saturating_add(1), measured, scale);
        (!self.same_geometry(&candidate)).then_some(candidate)
    }

    pub fn view_changed_from(&self, old: &Self) -> bool {
        self.logical_width != old.logical_width || self.logical_height != old.logical_height
    }

    pub fn scale_changed_from(&self, old: &Self) -> bool {
        self.scale.to_bits() != old.scale.to_bits()
    }

    pub fn origin_changed_from(&self, old: &Self) -> bool {
        self.snapped.x.to_bits() != old.snapped.x.to_bits()
            || self.snapped.y.to_bits() != old.snapped.y.to_bits()
    }

    /// True when CEF is expected to paint a different pixel extent than the
    /// logical 1× view.
    pub fn expects_scaled_pixels(&self) -> bool {
        (self.expected_width, self.expected_height)
            != (self.logical_width as u32, self.logical_height as u32)
    }

    /// Classify a painted BGRA pixel extent against this layout.
    pub fn classify_paint(&self, width: u32, height: u32) -> Option<ScaleMode> {
        if (width, height) == (self.expected_width, self.expected_height) {
            Some(ScaleMode::Exact)
        } else if (width, height) == (self.logical_width as u32, self.logical_height as u32) {
            Some(ScaleMode::FallbackLogical)
        } else {
            None
        }
    }

    /// Logical size in GPUI DIPs to draw a painted frame so `Exact` frames map
    /// 1:1 to device pixels and `FallbackLogical` frames fill the logical slot.
    pub fn image_logical_size(
        pixel_width: u32,
        pixel_height: u32,
        scale: f32,
        scale_mode: ScaleMode,
    ) -> (f32, f32) {
        let divisor = match scale_mode {
            ScaleMode::Exact => sanitize_scale(scale),
            ScaleMode::FallbackLogical => 1.0,
        };
        (pixel_width as f32 / divisor, pixel_height as f32 / divisor)
    }

    /// Translate a GPUI logical window coordinate into a logical CEF view
    /// coordinate, subtracting the measured page origin once. Returns `None`
    /// when the point falls outside the snapped page slot.
    pub fn hit_test(&self, window_x: f32, window_y: f32) -> Option<(i32, i32)> {
        if !window_x.is_finite() || !window_y.is_finite() {
            return None;
        }
        let local_x = window_x - self.snapped.x;
        let local_y = window_y - self.snapped.y;
        if local_x < 0.0
            || local_y < 0.0
            || local_x >= self.snapped.width
            || local_y >= self.snapped.height
        {
            return None;
        }
        let x = (local_x.floor() as i32).clamp(0, self.logical_width - 1);
        let y = (local_y.floor() as i32).clamp(0, self.logical_height - 1);
        Some((x, y))
    }

    /// Clamp a GPUI logical window coordinate into logical CEF view
    /// coordinates (for pointer moves and drags leaving the slot).
    pub fn pointer_to_view(&self, window_x: f32, window_y: f32) -> (i32, i32) {
        let local_x = if window_x.is_finite() {
            window_x - self.snapped.x
        } else {
            0.0
        };
        let local_y = if window_y.is_finite() {
            window_y - self.snapped.y
        } else {
            0.0
        };
        let x = (local_x.floor() as i32).clamp(0, self.logical_width - 1);
        let y = (local_y.floor() as i32).clamp(0, self.logical_height - 1);
        (x, y)
    }

    /// Convert a logical CEF view point to Linux screen device pixel
    /// coordinates for `CefRenderHandler::GetScreenPoint`.
    pub fn view_to_screen_pixels(&self, view_x: i32, view_y: i32) -> (i32, i32) {
        let sx = ((self.snapped.x + view_x as f32) * self.scale).round() as i32;
        let sy = ((self.snapped.y + view_y as f32) * self.scale).round() as i32;
        (sx, sy)
    }

    /// Root screen rectangle in logical DIPs covering the page origin and view.
    pub fn screen_bounds_dip(&self) -> (i32, i32) {
        let width = (self.snapped.x.ceil() as i32)
            .saturating_add(self.logical_width)
            .max(self.logical_width);
        let height = (self.snapped.y.ceil() as i32)
            .saturating_add(self.logical_height)
            .max(self.logical_height);
        (width, height)
    }
}

/// True when an opaque BGRA software frame is blank or partially uninitialized
/// (for example, a newly grown compositor surface whose old smaller quad left
/// transparent gutters along the far edges before the new frame activates).
pub fn is_incomplete_bgra(pixels: &[u8], width: u32, height: u32) -> bool {
    let (w, h) = (width as usize, height as usize);
    let Some(expected) = w.checked_mul(h).and_then(|n| n.checked_mul(4)) else {
        return true;
    };
    if expected == 0 || pixels.len() < expected {
        return true;
    }
    let alpha = |x: usize, y: usize| pixels[(y * w + x) * 4 + 3];
    alpha(0, 0) == 0
        || alpha(w - 1, 0) == 0
        || alpha(0, h - 1) == 0
        || alpha(w - 1, h - 1) == 0
        || alpha(w / 2, h / 2) == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Control {
    Navigate(Route),
    Back,
    Forward,
    Reload,
    StopLoad,
    Resize(PageLayout),
    SetFrameRate(u32),
    SetZoom(f64),
    Focus(bool),
    Input {
        document: u64,
        layout_revision: u64,
        input: Input,
    },
    DismissPopup,
    CancelCapture,
    SetAccessibility(bool),
    A11yAction(A11yActionRequest),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Input {
    Key(KeyInput),
    Pointer {
        x: f32,
        y: f32,
        modifiers: u32,
        action: PointerAction,
    },
    Ime(ImeCommand),
    Edit(EditCommand),
    Drag(TextDrag),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Event {
    pub document: u64,
    pub kind: Update,
}

#[derive(Serialize, Deserialize)]
pub enum Update {
    Committed(Route),
    Address(Route),
    Title(String),
    Loading {
        busy: bool,
        back: bool,
        forward: bool,
    },
    Cursor(CursorKind),
    Fullscreen(bool),
    Failed(String),
    RendererExited(i32),
    // Followed by width * height * 4 bytes, in Chromium's native BGRA order.
    Paint {
        layout_revision: u64,
        logical_width: i32,
        logical_height: i32,
        scale: f32,
        scale_mode: ScaleMode,
        width: u32,
        height: u32,
    },
    PopupShow {
        popup_id: u64,
        visible: bool,
    },
    PopupRect {
        popup_id: u64,
        rect: LogicalRect,
    },
    // Followed by width * height * 4 bytes, in Chromium's native BGRA order.
    PopupPaint {
        popup_id: u64,
        rect: LogicalRect,
        width: u32,
        height: u32,
    },
    Selection(SelectionSnapshot),
    CompositionRange(CompositionRangeSnapshot),
    TextInputState(TextInputModeState),
    ClipboardText(String),
    A11yTree(A11yTreeDelta),
    A11yLocations(Vec<A11yLocationChange>),
    A11yActionResult(A11yActionOutcome),
}

impl fmt::Debug for Update {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Committed(route) => f.debug_tuple("Committed").field(route).finish(),
            Self::Address(route) => f.debug_tuple("Address").field(route).finish(),
            Self::Title(title) => f.debug_tuple("Title").field(title).finish(),
            Self::Loading {
                busy,
                back,
                forward,
            } => f
                .debug_struct("Loading")
                .field("busy", busy)
                .field("back", back)
                .field("forward", forward)
                .finish(),
            Self::Failed(reason) => f.debug_tuple("Failed").field(reason).finish(),
            Self::RendererExited(code) => f.debug_tuple("RendererExited").field(code).finish(),
            Self::Paint {
                layout_revision,
                scale,
                scale_mode,
                width,
                height,
                ..
            } => f
                .debug_struct("Paint")
                .field("layout_revision", layout_revision)
                .field("scale", scale)
                .field("scale_mode", scale_mode)
                .field("width", width)
                .field("height", height)
                .finish(),
            Self::Cursor(cursor) => f.debug_tuple("Cursor").field(cursor).finish(),
            Self::Fullscreen(value) => f.debug_tuple("Fullscreen").field(value).finish(),
            Self::PopupShow { popup_id, visible } => f
                .debug_tuple("PopupShow")
                .field(popup_id)
                .field(visible)
                .finish(),
            Self::PopupRect { popup_id, rect } => f
                .debug_tuple("PopupRect")
                .field(popup_id)
                .field(rect)
                .finish(),
            Self::PopupPaint {
                popup_id,
                rect,
                width,
                height,
            } => f
                .debug_tuple("PopupPaint")
                .field(popup_id)
                .field(rect)
                .field(width)
                .field(height)
                .finish(),
            Self::Selection(s) => f.debug_tuple("Selection").field(s).finish(),
            Self::CompositionRange(c) => f.debug_tuple("CompositionRange").field(c).finish(),
            Self::TextInputState(m) => f.debug_tuple("TextInputState").field(m).finish(),
            Self::ClipboardText(text) => f
                .debug_struct("ClipboardText")
                .field("len", &text.len())
                .finish(),
            Self::A11yTree(delta) => f
                .debug_struct("A11yTree")
                .field("tree_id", &delta.tree_id)
                .field("nodes", &delta.nodes.len())
                .finish(),
            Self::A11yLocations(changes) => f
                .debug_struct("A11yLocations")
                .field("count", &changes.len())
                .finish(),
            Self::A11yActionResult(outcome) => {
                f.debug_tuple("A11yActionResult").field(outcome).finish()
            }
        }
    }
}

pub fn pixel_bytes(width: u32, height: u32) -> io::Result<usize> {
    match u64::from(width) * u64::from(height) {
        count @ 1..=16_777_216 => Ok(count as usize * 4),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid software frame size",
        )),
    }
}

// Cap framed JSON control/event messages (including full-page AX tree deltas,
// <= 4 MiB live DOM snapshots, and <= 8 MiB Reader figure image payloads)
// without allowing unbounded allocations from a corrupt length prefix.
const HEADER_LIMIT: usize = 16 * 1024 * 1024;

pub fn send(mut out: impl Write, value: &impl Serialize) -> io::Result<()> {
    let mut frame = Vec::with_capacity(128);
    frame.extend_from_slice(&[0u8; 4]);
    serde_json::to_writer(&mut frame, value)?;
    let payload_len = frame.len() - 4;
    if payload_len > HEADER_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized message",
        ));
    }
    frame[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    out.write_all(&frame)
}

pub fn receive<T: DeserializeOwned>(mut input: impl Read) -> io::Result<T> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > HEADER_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized message",
        ));
    }
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_compiled_documents_resolve() {
        for route in [
            Route::Journal,
            Route::Draft,
            Route::Geometry,
            Route::Controls,
        ] {
            assert_eq!(Route::resolve(route.url()), Some(route));
        }
        for uri in [
            "omasium://journal/../",
            "omasium://journal.org/",
            "https://draft/",
            "file:///",
        ] {
            assert_eq!(Route::resolve(uri), None);
        }
    }

    #[test]
    fn transport_bounds_and_framing() {
        assert_eq!(pixel_bytes(3456, 2234).unwrap(), 3456 * 2234 * 4);
        assert!(pixel_bytes(u32::MAX, u32::MAX).is_err());
        assert!(pixel_bytes(0, 100).is_err());
        assert!(receive::<Event>(&u32::MAX.to_le_bytes()[..]).is_err());
        let mut bytes = vec![];
        send(&mut bytes, &Control::Back).unwrap();
        send(&mut bytes, &Control::DismissPopup).unwrap();
        send(&mut bytes, &Control::CancelCapture).unwrap();
        send(&mut bytes, &Control::Forward).unwrap();
        let mut read = bytes.as_slice();
        assert!(matches!(receive(&mut read).unwrap(), Control::Back));
        assert!(matches!(receive(&mut read).unwrap(), Control::DismissPopup));
        assert!(matches!(
            receive(&mut read).unwrap(),
            Control::CancelCapture
        ));
        assert!(matches!(receive(&mut read).unwrap(), Control::Forward));
        assert!(receive::<Control>(&bytes[..5]).is_err());
    }

    #[test]
    fn expected_pixels_at_standard_fractional_and_odd_sizes() {
        assert_eq!(expected_pixels(800, 600, 1.0), (800, 600));
        assert_eq!(expected_pixels(800, 600, 1.25), (1000, 750));
        assert_eq!(expected_pixels(800, 600, 2.0), (1600, 1200));
        // Odd view dimensions match Chromium's ScaleToCeiledSize.
        assert_eq!(expected_pixels(777, 533, 1.0), (777, 533));
        assert_eq!(expected_pixels(777, 533, 1.25), (972, 667));
        assert_eq!(expected_pixels(777, 533, 2.0), (1554, 1066));
    }

    #[test]
    fn outer_edge_snapping_covers_slot_without_seams() {
        // 42px toolbar at 1.25x snaps its bottom edge to 52 device pixels
        // (half-toward-zero: 52.5 -> 52). The page slot starts at 52 too.
        let layout = PageLayout::new(1, PageBounds::new(0.0, 42.0, 800.0, 600.0), 1.25);
        assert_eq!(layout.slot_pixel_width, 1000);
        assert_eq!(layout.slot_pixel_height, 750);
        assert_eq!(layout.logical_width, 800);
        assert_eq!(layout.logical_height, 600);
        assert_eq!((layout.expected_width, layout.expected_height), (1000, 750));
        assert!((layout.snapped.y - 41.6).abs() < 1e-4);

        // Odd width and non-zero rail origin at fractional scales always
        // produce a CEF pixel extent >= the snapped GPUI slot extent.
        for scale in [1.0_f32, 1.25, 1.5, 1.75, 2.0, 2.5] {
            for (x, y, w, h) in [
                (0.0, 42.0, 777.0, 533.0),
                (213.0, 42.0, 601.0, 419.0),
                (0.0, 0.0, 801.0, 601.0),
            ] {
                let l = PageLayout::new(1, PageBounds::new(x, y, w, h), scale);
                assert!(
                    l.expected_width >= l.slot_pixel_width
                        && l.expected_height >= l.slot_pixel_height,
                    "CEF pixels must cover snapped slot at {scale}x for ({x},{y},{w},{h}): {l:?}"
                );
            }
        }
    }

    #[test]
    fn layout_revision_advances_monotonically_and_tracks_changes() {
        let r1 = PageLayout::new(1, PageBounds::new(0.0, 42.0, 800.0, 600.0), 1.0);
        // Identical measurement produces no new revision.
        assert!(
            r1.next(PageBounds::new(0.0, 42.0, 800.0, 600.0), 1.0)
                .is_none()
        );
        // Scale-only change (1x -> 1.25x) bumps revision without changing view.
        let r2 = r1
            .next(PageBounds::new(0.0, 42.0, 800.0, 600.0), 1.25)
            .unwrap();
        assert_eq!(r2.revision, 2);
        assert!(r2.scale_changed_from(&r1));
        assert!(!r2.view_changed_from(&r1));
        assert_eq!((r2.expected_width, r2.expected_height), (1000, 750));

        // Rail opening shifts origin and narrows view -> revision 3.
        let r3 = r2
            .next(PageBounds::new(220.0, 42.0, 580.0, 600.0), 1.25)
            .unwrap();
        assert_eq!(r3.revision, 3);
        assert!(r3.origin_changed_from(&r2));
        assert!(r3.view_changed_from(&r2));

        // Returning to original bounds/scale still produces a strictly higher
        // revision (4 > 1) so retired frames from rev 1 cannot match rev 4.
        let r4 = r3
            .next(PageBounds::new(0.0, 42.0, 800.0, 600.0), 1.0)
            .unwrap();
        assert_eq!(r4.revision, 4);
        assert!(r4.same_geometry(&r1));
    }

    #[test]
    fn logical_hit_testing_subtracts_measured_origin_once() {
        // Page shifted by a 200px left rail and 42px top bar at 2x scale.
        let layout = PageLayout::new(1, PageBounds::new(200.0, 42.0, 800.0, 600.0), 2.0);
        // Points in the rail or top bar miss the page.
        assert_eq!(layout.hit_test(199.9, 100.0), None);
        assert_eq!(layout.hit_test(300.0, 41.9), None);
        assert_eq!(layout.hit_test(1000.0, 100.0), None);
        assert_eq!(layout.hit_test(300.0, 642.0), None);
        // Corners land on exact logical view coordinates regardless of scale.
        assert_eq!(layout.hit_test(200.0, 42.0), Some((0, 0)));
        assert_eq!(layout.hit_test(999.5, 42.5), Some((799, 0)));
        assert_eq!(layout.hit_test(200.5, 641.5), Some((0, 599)));
        assert_eq!(layout.hit_test(999.5, 641.5), Some((799, 599)));
        // Screen pixels convert only at the CEF GetScreenPoint boundary.
        assert_eq!(layout.view_to_screen_pixels(0, 0), (400, 84));
        assert_eq!(layout.view_to_screen_pixels(10, 20), (420, 124));
    }

    #[test]
    fn paint_classification_blank_detection_and_zoom_math() {
        let layout = PageLayout::from_view(1, 800, 600, 2.0);
        assert_eq!(layout.classify_paint(1600, 1200), Some(ScaleMode::Exact));
        assert_eq!(
            layout.classify_paint(800, 600),
            Some(ScaleMode::FallbackLogical)
        );
        assert_eq!(layout.classify_paint(1000, 750), None);
        assert_eq!(
            PageLayout::image_logical_size(1600, 1200, 2.0, ScaleMode::Exact),
            (800.0, 600.0)
        );
        assert_eq!(
            PageLayout::image_logical_size(800, 600, 2.0, ScaleMode::FallbackLogical),
            (800.0, 600.0)
        );

        // Completely blank 2x2 frame is incomplete.
        assert!(is_incomplete_bgra(&[0u8; 16], 2, 2));
        // Partially painted 2x2 frame with a transparent bottom-right gutter is incomplete.
        let partial = [1, 2, 3, 255, 1, 2, 3, 255, 1, 2, 3, 255, 0, 0, 0, 0];
        assert!(is_incomplete_bgra(&partial, 2, 2));
        // Fully opaque 2x2 frame is complete.
        let opaque = [1, 2, 3, 255, 1, 2, 3, 255, 1, 2, 3, 255, 1, 2, 3, 255];
        assert!(!is_incomplete_bgra(&opaque, 2, 2));
        assert!(is_incomplete_bgra(&[], 0, 0));

        let level = zoom_level_for_factor(1.25);
        assert!((zoom_factor_for_level(level) - 1.25).abs() < 1e-6);
        assert_eq!(zoom_level_for_factor(1.0), 0.0);
    }

    #[test]
    fn address_input_parses_local_web_domains_and_search_while_blocking_unsafe_schemes() {
        assert_eq!(
            Route::from_address_input("omasium://journal"),
            Some(Route::Journal)
        );
        assert_eq!(
            Route::from_address_input("https://google.com/search?q=test"),
            Some(Route::Web("https://google.com/search?q=test".into()))
        );
        assert_eq!(
            Route::from_address_input("google.com"),
            Some(Route::Web("https://google.com".into()))
        );
        assert_eq!(
            Route::from_address_input("localhost:3000/app"),
            Some(Route::Web("http://localhost:3000/app".into()))
        );
        assert_eq!(
            Route::from_address_input("google"),
            Some(Route::Web("https://duckduckgo.com/?q=google".into()))
        );
        assert_eq!(
            Route::from_address_input("rust smooth scroll"),
            Some(Route::Web(
                "https://duckduckgo.com/?q=rust+smooth+scroll".into()
            ))
        );
        for blocked in [
            "",
            "   ",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
            "omasium://unknown/",
            "omasium://journal/../",
            "https://",
        ] {
            assert_eq!(
                Route::from_address_input(blocked),
                None,
                "expected {blocked:?} to be rejected"
            );
        }
    }

    #[test]
    fn frame_rate_derives_from_refresh_interval_and_clamps() {
        assert_eq!(frame_rate_from_interval(None), 60);
        assert_eq!(
            frame_rate_from_interval(Some(Duration::from_micros(8_333))),
            120
        );
        assert_eq!(
            frame_rate_from_interval(Some(Duration::from_micros(16_667))),
            60
        );
        assert_eq!(
            frame_rate_from_interval(Some(Duration::from_micros(1_000))),
            240
        );
        assert_eq!(
            frame_rate_from_interval(Some(Duration::from_millis(100))),
            30
        );
    }

    #[test]
    fn intel_debug_noccs_merges_without_duplicates_and_respects_opt_out() {
        assert_eq!(intel_debug_with_noccs(None), "noccs");
        assert_eq!(intel_debug_with_noccs(Some("")), "noccs");
        assert_eq!(intel_debug_with_noccs(Some("perf")), "perf,noccs");
        assert_eq!(intel_debug_with_noccs(Some("perf, noccs")), "perf,noccs");
        assert_eq!(intel_debug_with_noccs(Some("NOCCS")), "NOCCS");

        assert_eq!(wayland_cef_intel_debug_override(false, None, None), None);
        assert_eq!(
            wayland_cef_intel_debug_override(true, Some("1"), None),
            None
        );
        assert_eq!(
            wayland_cef_intel_debug_override(true, Some("0"), None),
            Some("noccs".to_owned())
        );
        assert_eq!(
            wayland_cef_intel_debug_override(true, Some(""), Some("perf")),
            Some("perf,noccs".to_owned())
        );
        assert_eq!(
            wayland_cef_intel_debug_override(true, None, Some("perf,noccs")),
            Some("perf,noccs".to_owned())
        );
    }

    #[test]
    fn detects_intel_vendor_in_drm_sysfs_layout() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_intel_drm_gpu_in(dir.path()));

        let amd = dir.path().join("card0/device");
        std::fs::create_dir_all(&amd).unwrap();
        std::fs::write(amd.join("vendor"), "0x1002\n").unwrap();
        assert!(!has_intel_drm_gpu_in(dir.path()));

        let ignored = dir.path().join("version/device");
        std::fs::create_dir_all(&ignored).unwrap();
        std::fs::write(ignored.join("vendor"), "0x8086\n").unwrap();
        assert!(!has_intel_drm_gpu_in(dir.path()));

        let intel = dir.path().join("renderD128/device");
        std::fs::create_dir_all(&intel).unwrap();
        std::fs::write(intel.join("vendor"), "0x8086\n").unwrap();
        assert!(has_intel_drm_gpu_in(dir.path()));
    }
}

#[cfg(test)]
mod address_preferences {
    use super::*;
    #[test]
    fn search_respects_bangs_custom_templates_literal_input_and_hosts() {
        let resolve = |text| {
            Route::from_input_with_search(text, "https://example.org/find?q={query}")
                .unwrap()
                .url()
                .to_owned()
        };
        assert_eq!(
            resolve("!gh hello & world"),
            "https://github.com/search?q=hello+%26+world"
        );
        assert_eq!(
            resolve("!mdn Blob"),
            "https://developer.mozilla.org/en-US/search?q=Blob"
        );
        assert_eq!(
            resolve("!arch sway"),
            "https://wiki.archlinux.org/index.php?search=sway"
        );
        assert_eq!(
            resolve("!wow cats"),
            "https://example.org/find?q=%21wow+cats"
        );
        assert_eq!(
            resolve("? !gh rust"),
            "https://example.org/find?q=%21gh+rust"
        );
        assert_eq!(resolve("localhost:9000/x"), "http://localhost:9000/x");
        assert_eq!(resolve("example.org"), "https://example.org");
        assert!(
            Route::from_input_with_search("data:text/html,x", "https://example.org/{query}")
                .is_none()
        );
    }

    #[test]
    fn external_protocol_scheme_accepts_desktop_deep_links_and_blocks_unsafe_schemes() {
        assert_eq!(
            extract_external_protocol_scheme(
                "claude://claude.ai/login/callback?code=abc&state=123"
            )
            .as_deref(),
            Some("claude")
        );
        assert_eq!(
            extract_external_protocol_scheme("CLAUDE-CLI://auth?token=xyz").as_deref(),
            Some("claude-cli")
        );
        assert_eq!(
            extract_external_protocol_scheme("vscode://vscode.github-authentication/did-auth")
                .as_deref(),
            Some("vscode")
        );
        assert_eq!(
            extract_external_protocol_scheme("mailto:hello@example.com").as_deref(),
            Some("mailto")
        );
        assert_eq!(
            extract_external_protocol_scheme("slack://open?team=T123").as_deref(),
            Some("slack")
        );

        for rejected in [
            "",
            "claude:",
            "http://example.com",
            "https://claude.ai/chat",
            "file:///etc/passwd",
            "FILE:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>hi</h1>",
            "blob:https://claude.ai/123",
            "about:blank",
            "omasium://journal/",
            "chrome-devtools://devtools/bundled/inspector.html",
            "view-source:https://example.com",
            "claude://bad\nnewline",
            "claude://has space",
            "localhost:3000/callback",
        ] {
            assert_eq!(
                extract_external_protocol_scheme(rejected),
                None,
                "expected scheme rejection for {rejected:?}"
            );
        }

        assert_eq!(
            origin_from_http_url("https://Claude.AI/chat/123?foo=bar").as_deref(),
            Some("https://claude.ai")
        );
        assert_eq!(
            origin_from_http_url("http://localhost:3000/callback").as_deref(),
            Some("http://localhost:3000")
        );
        assert_eq!(origin_from_http_url("claude://open"), None);
    }
}
