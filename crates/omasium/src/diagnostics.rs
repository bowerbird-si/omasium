//! Structured frame-production diagnostic types, CLI options, evaluation and reporting.
//! Keep raw file descriptors and page text out of every type in this module.
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const REPORT_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_WIDTH: i32 = 800;
pub const DEFAULT_HEIGHT: i32 = 600;
pub const DEFAULT_SCALES: [f32; 3] = [1.0, 1.25, 2.0];
pub const DEFAULT_DEADLINE_MS: u64 = 12_000;
pub const FRAMES_FIXTURE_PATH: &str = "fixtures/frames.html";

pub const LOCK_SHA256: &str = env!("OMASIUM_LOCK_SHA256");
pub const FRAMES_FIXTURE_SHA256: &str = env!("OMASIUM_FRAMES_FIXTURE_SHA256");

pub const CHECK_FRAMES_USAGE: &str = "\
Usage: omasium --check-frames [OPTIONS]

Run opt-in offscreen CEF frame diagnostics against the embedded local fixture.

Options:
  --mode <both|software|accelerated>  Frame callback modes to test (default: both)
  --scales <s1,s2,...>                Comma-separated device scales (default: 1,1.25,2)
  --size <WxH>                        Logical view size in CSS pixels (default: 800x600)
  --deadline-ms <ms>                  Per-case timeout in milliseconds (default: 12000)
  --output <path>                     Save machine-readable JSON report to <path>
  --json                              Print machine-readable JSON report to stdout
  -h, --help                          Show this help text

Exit codes:
  0  Diagnostic completed with no failed assertions (untested/unsupported allowed)
  1  One or more assertions failed or the engine helper could not run
  2  Invalid command-line arguments";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameMode {
    Software,
    Accelerated,
}

impl FrameMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Accelerated => "accelerated",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeSelection {
    Both,
    Software,
    Accelerated,
}

impl ModeSelection {
    pub fn modes(self) -> &'static [FrameMode] {
        match self {
            Self::Both => &[FrameMode::Software, FrameMode::Accelerated],
            Self::Software => &[FrameMode::Software],
            Self::Accelerated => &[FrameMode::Accelerated],
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CheckFramesOptions {
    pub mode: ModeSelection,
    pub scales: Vec<f32>,
    pub logical_view: Extent,
    pub deadline_ms: u64,
    pub output: Option<PathBuf>,
    pub json_stdout: bool,
    pub help: bool,
}

impl Default for CheckFramesOptions {
    fn default() -> Self {
        Self {
            mode: ModeSelection::Both,
            scales: DEFAULT_SCALES.to_vec(),
            logical_view: Extent {
                width: DEFAULT_WIDTH,
                height: DEFAULT_HEIGHT,
            },
            deadline_ms: DEFAULT_DEADLINE_MS,
            output: None,
            json_stdout: false,
            help: false,
        }
    }
}

impl CheckFramesOptions {
    pub fn parse<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut opts = Self::default();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            let arg = arg.as_ref();
            match arg {
                "-h" | "--help" => {
                    opts.help = true;
                    return Ok(opts);
                }
                "--json" => opts.json_stdout = true,
                "--output" => {
                    let path = iter
                        .next()
                        .ok_or_else(|| "--output requires a file path".to_string())?;
                    let path = path.as_ref();
                    if path.is_empty() {
                        return Err("--output path must not be empty".to_string());
                    }
                    opts.output = Some(PathBuf::from(path));
                }
                "--mode" => {
                    let value = iter.next().ok_or_else(|| {
                        "--mode requires both, software, or accelerated".to_string()
                    })?;
                    opts.mode = match value.as_ref() {
                        "both" => ModeSelection::Both,
                        "software" => ModeSelection::Software,
                        "accelerated" => ModeSelection::Accelerated,
                        other => {
                            return Err(format!(
                                "invalid --mode {other:?}; expected both, software, or accelerated"
                            ));
                        }
                    };
                }
                "--scales" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--scales requires a comma-separated list".to_string())?;
                    let mut scales = Vec::new();
                    for part in value.as_ref().split(',') {
                        let parsed: f32 = part
                            .trim()
                            .parse()
                            .map_err(|_| format!("invalid scale {part:?}"))?;
                        if !(0.25..=8.0).contains(&parsed) {
                            return Err(format!("scale {parsed} out of supported range [0.25, 8]"));
                        }
                        scales.push(parsed);
                    }
                    if scales.is_empty() {
                        return Err("--scales requires at least one scale".to_string());
                    }
                    opts.scales = scales;
                }
                "--size" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--size requires WxH (for example 800x600)".to_string())?;
                    let (w, h) = value.as_ref().split_once(['x', 'X']).ok_or_else(|| {
                        format!("invalid --size {:?}; expected WxH", value.as_ref())
                    })?;
                    let width: i32 = w
                        .parse()
                        .map_err(|_| format!("invalid width {w:?} in --size"))?;
                    let height: i32 = h
                        .parse()
                        .map_err(|_| format!("invalid height {h:?} in --size"))?;
                    if !(64..=4096).contains(&width) || !(64..=4096).contains(&height) {
                        return Err(format!(
                            "logical view {width}x{height} out of supported range 64..=4096"
                        ));
                    }
                    opts.logical_view = Extent { width, height };
                }
                "--deadline-ms" => {
                    let value = iter
                        .next()
                        .ok_or_else(|| "--deadline-ms requires milliseconds".to_string())?;
                    let ms: u64 = value
                        .as_ref()
                        .parse()
                        .map_err(|_| format!("invalid --deadline-ms {:?}", value.as_ref()))?;
                    if !(500..=120_000).contains(&ms) {
                        return Err(format!(
                            "deadline {ms} ms out of supported range 500..=120000"
                        ));
                    }
                    opts.deadline_ms = ms;
                }
                other => return Err(format!("unknown option for --check-frames: {other}")),
            }
        }
        // The size and scale can be individually valid and together require
        // gigabytes for a single frame. Apply the live view's pixel budget.
        for &scale in &opts.scales {
            let pixels = expected_pixels(opts.logical_view, scale);
            if crate::pixel_bytes(pixels.width as u32, pixels.height as u32).is_err() {
                return Err(format!(
                    "expected frame {}x{} at {scale}x must contain 1..=16777216 pixels",
                    pixels.width, pixels.height
                ));
            }
        }
        Ok(opts)
    }

    pub fn requests(&self) -> Vec<FrameCaseRequest> {
        let mut out = Vec::with_capacity(self.mode.modes().len() * self.scales.len());
        for &mode in self.mode.modes() {
            for &scale in &self.scales {
                out.push(FrameCaseRequest::new(
                    mode,
                    self.logical_view,
                    scale,
                    self.deadline_ms,
                ));
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extent {
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtentF {
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RectReport {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameCaseRequest {
    pub mode: FrameMode,
    pub logical_view: Extent,
    pub scale: f32,
    pub expected_pixels: Extent,
    pub deadline_ms: u64,
}

impl FrameCaseRequest {
    pub fn new(mode: FrameMode, logical_view: Extent, scale: f32, deadline_ms: u64) -> Self {
        Self {
            mode,
            logical_view,
            scale,
            expected_pixels: expected_pixels(logical_view, scale),
            deadline_ms,
        }
    }

    pub fn id(&self) -> String {
        format!("{}@{}x", self.mode.as_str(), format_scale(self.scale))
    }
}

pub fn expected_pixels(logical_view: Extent, scale: f32) -> Extent {
    let (width, height) = crate::expected_pixels(logical_view.width, logical_view.height, scale);
    Extent {
        width: width as i32,
        height: height as i32,
    }
}

pub fn format_scale(scale: f32) -> String {
    scale.to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedCallback {
    None,
    Software,
    Accelerated,
    Both,
}

impl ObservedCallback {
    pub fn from_counts(software: u32, accelerated: u32) -> Self {
        match (software > 0, accelerated > 0) {
            (false, false) => Self::None,
            (true, false) => Self::Software,
            (false, true) => Self::Accelerated,
            (true, true) => Self::Both,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Software => "software",
            Self::Accelerated => "accelerated",
            Self::Both => "both",
        }
    }
}

/// Strictly numeric and boolean telemetry published by `fixtures/frames.html`.
/// Never carries DOM or page text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageObservation {
    pub ready: bool,
    pub css_width: f64,
    pub css_height: f64,
    pub device_pixel_ratio: f64,
    pub frame_number: u32,
    pub has_select_menu: bool,
    pub corner_count: u32,
}

/// Plane metadata observed inside CEF paint callbacks.
/// Raw file descriptors are intentionally excluded (`has_fd` records presence only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaneMetadata {
    pub stride: u32,
    pub offset: u64,
    pub size: u64,
    pub has_fd: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CornerSamples {
    pub top_left: String,
    pub top_right: String,
    pub bottom_left: String,
    pub bottom_right: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedFrame {
    pub callback: FrameMode,
    pub visible_size: Extent,
    pub coded_size: Option<Extent>,
    pub visible_rect: Option<RectReport>,
    pub content_rect: Option<RectReport>,
    pub dirty_regions: Vec<RectReport>,
    pub dirty_region_total: usize,
    pub format: String,
    pub plane_count: u32,
    pub planes: Vec<PlaneMetadata>,
    pub modifier: Option<String>,
    pub modifier_name: Option<String>,
    pub timestamp: Option<u64>,
    pub capture_counter: Option<u64>,
    pub callback_duration_us: u64,
    pub corners_bgra: Option<CornerSamples>,
}

/// Pure CEF-side observation returned by `omasium-cef --frames`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CefObservation {
    pub actual_callback: ObservedCallback,
    pub software_paint_count: u32,
    pub accelerated_paint_count: u32,
    pub popup_paint_count: u32,
    pub screen_info_queries: u32,
    pub screen_info_scale_returned: Option<f32>,
    pub page: Option<PageObservation>,
    pub frame: Option<ObservedFrame>,
    pub wall_ms: u64,
    pub timed_out: bool,
    pub clean_shutdown: bool,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterProbeStatus {
    Available,
    SoftwareOnly,
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterExtensions {
    pub external_memory_fd: bool,
    pub external_memory_dma_buf: bool,
    pub image_drm_format_modifier: bool,
    pub external_semaphore_fd: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFileCapabilities {
    pub importable: bool,
    pub exportable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModifierCapability {
    pub format: String,
    pub modifier: String,
    pub modifier_name: Option<String>,
    pub supported: bool,
    pub plane_count: Option<u32>,
    pub dma_buf_importable: bool,
    pub dma_buf_exportable: bool,
    pub sampled: bool,
    pub transfer_src: bool,
    pub transfer_dst_and_sampled: bool,
}

/// Host graphics adapter capabilities queried separately from CEF.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    pub status: AdapterProbeStatus,
    pub reason: Option<String>,
    pub api: String,
    pub gpu: Option<String>,
    pub device_type: Option<String>,
    pub is_software: Option<bool>,
    pub vendor_id: Option<String>,
    pub device_id: Option<String>,
    pub driver: Option<String>,
    pub driver_info: Option<String>,
    pub api_version: Option<String>,
    pub extensions: AdapterExtensions,
    pub sync_file_semaphore: Option<SyncFileCapabilities>,
    pub modifier_queries: Vec<ModifierCapability>,
}

impl AdapterCapabilities {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            status: AdapterProbeStatus::Unavailable,
            reason: Some(reason.into()),
            api: "vulkan".into(),
            gpu: None,
            device_type: None,
            is_software: None,
            vendor_id: None,
            device_id: None,
            driver: None,
            driver_info: None,
            api_version: None,
            extensions: AdapterExtensions::default(),
            sync_file_semaphore: None,
            modifier_queries: Vec::new(),
        }
    }

    pub fn has_hardware_gpu(&self) -> bool {
        self.status == AdapterProbeStatus::Available && self.is_software == Some(false)
    }

    pub fn modifier_capability(&self, format: &str, modifier: &str) -> Option<&ModifierCapability> {
        self.modifier_queries
            .iter()
            .find(|q| q.format == format && q.modifier == modifier)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportInputs {
    pub lock_sha256: String,
    pub fixture_path: String,
    pub fixture_sha256: String,
}

impl ReportInputs {
    pub fn current() -> Self {
        Self {
            lock_sha256: LOCK_SHA256.to_owned(),
            fixture_path: FRAMES_FIXTURE_PATH.to_owned(),
            fixture_sha256: FRAMES_FIXTURE_SHA256.to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostEnvironment {
    pub arch: String,
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub page_bytes: usize,
    pub desktop: Option<String>,
    pub session_type: Option<String>,
    pub wayland_display_present: bool,
    pub ozone_platform: String,
    pub drm_render_nodes_accessible: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertionStatus {
    Pass,
    Fail,
    Unsupported,
    Untested,
}

impl AssertionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Unsupported => "unsupported",
            Self::Untested => "untested",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResult {
    pub status: AssertionStatus,
    pub detail: String,
}

impl AssertionResult {
    pub fn new(status: AssertionStatus, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaseAssertions {
    pub fixture: AssertionResult,
    pub callback: AssertionResult,
    pub resolution: AssertionResult,
    pub import: AssertionResult,
    pub presentation: AssertionResult,
}

impl CaseAssertions {
    pub fn ordered(&self) -> [(&'static str, &AssertionResult); 5] {
        [
            ("fixture", &self.fixture),
            ("callback", &self.callback),
            ("resolution", &self.resolution),
            ("import", &self.import),
            ("presentation", &self.presentation),
        ]
    }

    pub fn first_failing_stage(&self) -> Option<String> {
        self.ordered()
            .into_iter()
            .find(|(_, result)| result.status == AssertionStatus::Fail)
            .map(|(name, _)| name.to_owned())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameCaseReport {
    pub id: String,
    pub requested: FrameCaseRequest,
    pub skipped_reason: Option<String>,
    pub cef: Option<CefObservation>,
    pub assertions: CaseAssertions,
    pub first_failing_stage: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionCounts {
    pub pass: usize,
    pub fail: usize,
    pub unsupported: usize,
    pub untested: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportSummary {
    pub total_cases: usize,
    pub assertion_counts: AssertionCounts,
    pub first_failing_case: Option<String>,
    pub first_failing_stage: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameDiagnosticsReport {
    pub schema_version: u32,
    pub utc: String,
    pub engine: Option<String>,
    pub inputs: ReportInputs,
    pub environment: HostEnvironment,
    pub adapter: AdapterCapabilities,
    pub cases: Vec<FrameCaseReport>,
    pub summary: ReportSummary,
}

pub fn drm_modifier_name(modifier: u64) -> Option<&'static str> {
    match modifier {
        0x0000_0000_0000_0000 => Some("DRM_FORMAT_MOD_LINEAR"),
        0x00ff_ffff_ffff_ffff => Some("DRM_FORMAT_MOD_INVALID"),
        0x0100_0000_0000_0001 => Some("I915_FORMAT_MOD_X_TILED"),
        0x0100_0000_0000_0002 => Some("I915_FORMAT_MOD_Y_TILED"),
        0x0100_0000_0000_0003 => Some("I915_FORMAT_MOD_Yf_TILED"),
        0x0100_0000_0000_0006 => Some("I915_FORMAT_MOD_Y_TILED_GEN12_RC_CCS"),
        0x0100_0000_0000_0007 => Some("I915_FORMAT_MOD_Y_TILED_GEN12_MC_CCS"),
        0x0100_0000_0000_0008 => Some("I915_FORMAT_MOD_Y_TILED_GEN12_RC_CCS_CC"),
        0x0100_0000_0000_0009 => Some("I915_FORMAT_MOD_4_TILED"),
        0x0100_0000_0000_000a => Some("I915_FORMAT_MOD_4_TILED_DG2_RC_CCS"),
        0x0100_0000_0000_000b => Some("I915_FORMAT_MOD_4_TILED_DG2_MC_CCS"),
        0x0100_0000_0000_000c => Some("I915_FORMAT_MOD_4_TILED_DG2_RC_CCS_CC"),
        0x0100_0000_0000_000d => Some("I915_FORMAT_MOD_4_TILED_MTL_RC_CCS"),
        0x0100_0000_0000_000e => Some("I915_FORMAT_MOD_4_TILED_MTL_MC_CCS"),
        0x0100_0000_0000_000f => Some("I915_FORMAT_MOD_4_TILED_MTL_RC_CCS_CC"),
        0x0c00_0000_0000_0001 => Some("DRM_FORMAT_MOD_APPLE_GPU_TILED"),
        0x0c00_0000_0000_0002 => Some("DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED"),
        _ => None,
    }
}

pub fn format_modifier(modifier: u64) -> String {
    format!("0x{modifier:016x}")
}

pub fn parse_modifier(hex: &str) -> Option<u64> {
    u64::from_str_radix(hex.strip_prefix("0x").unwrap_or(hex), 16).ok()
}

pub fn skipped_case(request: FrameCaseRequest, reason: impl Into<String>) -> FrameCaseReport {
    let reason = reason.into();
    let assertions = CaseAssertions {
        fixture: AssertionResult::new(AssertionStatus::Untested, reason.clone()),
        callback: AssertionResult::new(AssertionStatus::Untested, reason.clone()),
        resolution: AssertionResult::new(AssertionStatus::Untested, reason.clone()),
        import: AssertionResult::new(AssertionStatus::Untested, reason.clone()),
        presentation: AssertionResult::new(
            AssertionStatus::Untested,
            "offscreen diagnostic does not present in a window",
        ),
    };
    FrameCaseReport {
        id: request.id(),
        requested: request,
        skipped_reason: Some(reason),
        cef: None,
        assertions,
        first_failing_stage: None,
    }
}

pub fn evaluate_case(
    request: FrameCaseRequest,
    cef: CefObservation,
    adapter: &AdapterCapabilities,
) -> FrameCaseReport {
    let fixture = evaluate_fixture(&cef);
    let callback = evaluate_callback(&request, &cef);
    let resolution = evaluate_resolution(&request, &cef, callback.status);
    let import = evaluate_import(&request, &cef, callback.status, adapter);
    let presentation = AssertionResult::new(
        AssertionStatus::Untested,
        "offscreen diagnostic does not present in a window",
    );

    let assertions = CaseAssertions {
        fixture,
        callback,
        resolution,
        import,
        presentation,
    };
    let first_failing_stage = assertions.first_failing_stage();
    FrameCaseReport {
        id: request.id(),
        requested: request,
        skipped_reason: None,
        cef: Some(cef),
        assertions,
        first_failing_stage,
    }
}

fn evaluate_fixture(cef: &CefObservation) -> AssertionResult {
    if let Some(error) = &cef.error {
        return AssertionResult::new(AssertionStatus::Fail, format!("CEF case error: {error}"));
    }
    if cef.timed_out {
        return AssertionResult::new(
            AssertionStatus::Fail,
            "case reached its bounded deadline before completion",
        );
    }
    let Some(page) = &cef.page else {
        return AssertionResult::new(
            AssertionStatus::Fail,
            "fixture did not publish viewport metrics",
        );
    };
    if !page.ready {
        return AssertionResult::new(AssertionStatus::Fail, "fixture DOM checks did not complete");
    }
    if page.corner_count != 4 {
        return AssertionResult::new(
            AssertionStatus::Fail,
            format!("expected 4 corner markers, observed {}", page.corner_count),
        );
    }
    if !page.has_select_menu {
        return AssertionResult::new(AssertionStatus::Fail, "HTML select menu check failed");
    }
    if page.frame_number < 2 {
        return AssertionResult::new(
            AssertionStatus::Fail,
            format!(
                "moving frame counter did not advance (frame_number={})",
                page.frame_number
            ),
        );
    }
    if !cef.clean_shutdown {
        return AssertionResult::new(
            AssertionStatus::Fail,
            "CEF helper did not exit cleanly after closing the browser",
        );
    }
    AssertionResult::new(
        AssertionStatus::Pass,
        format!(
            "DOM ready, frame #{}, 4 corners, select present, clean shutdown",
            page.frame_number
        ),
    )
}

fn evaluate_callback(request: &FrameCaseRequest, cef: &CefObservation) -> AssertionResult {
    match request.mode {
        FrameMode::Software => {
            if cef.software_paint_count > 0
                && cef
                    .frame
                    .as_ref()
                    .is_some_and(|f| f.callback == FrameMode::Software)
            {
                AssertionResult::new(
                    AssertionStatus::Pass,
                    format!(
                        "received {} software OnPaint callback(s)",
                        cef.software_paint_count
                    ),
                )
            } else {
                AssertionResult::new(
                    AssertionStatus::Fail,
                    format!(
                        "software mode requested but actual callback was {}",
                        cef.actual_callback.as_str()
                    ),
                )
            }
        }
        FrameMode::Accelerated => {
            if cef.accelerated_paint_count > 0 {
                if let Some(frame) = cef
                    .frame
                    .as_ref()
                    .filter(|f| f.callback == FrameMode::Accelerated)
                {
                    if frame.plane_count > 0 && !frame.planes.is_empty() {
                        AssertionResult::new(
                            AssertionStatus::Pass,
                            format!(
                                "received {} OnAcceleratedPaint callback(s), {} plane(s), modifier {}",
                                cef.accelerated_paint_count,
                                frame.plane_count,
                                frame.modifier.as_deref().unwrap_or("none")
                            ),
                        )
                    } else {
                        AssertionResult::new(
                            AssertionStatus::Fail,
                            "OnAcceleratedPaint delivered zero planes",
                        )
                    }
                } else {
                    AssertionResult::new(
                        AssertionStatus::Fail,
                        "OnAcceleratedPaint count incremented without frame metadata",
                    )
                }
            } else if cef.software_paint_count > 0 {
                AssertionResult::new(
                    AssertionStatus::Fail,
                    format!(
                        "accelerated mode requested but CEF delivered only {} software OnPaint callback(s)",
                        cef.software_paint_count
                    ),
                )
            } else {
                AssertionResult::new(
                    AssertionStatus::Fail,
                    "accelerated mode requested but no view paint callback arrived",
                )
            }
        }
    }
}

fn evaluate_resolution(
    request: &FrameCaseRequest,
    cef: &CefObservation,
    callback_status: AssertionStatus,
) -> AssertionResult {
    if callback_status != AssertionStatus::Pass {
        return AssertionResult::new(
            AssertionStatus::Untested,
            "skipped resolution check because the requested paint callback did not pass",
        );
    }
    let Some(page) = &cef.page else {
        return AssertionResult::new(
            AssertionStatus::Fail,
            "missing page CSS viewport and devicePixelRatio",
        );
    };
    let Some(frame) = &cef.frame else {
        return AssertionResult::new(AssertionStatus::Fail, "missing observed frame geometry");
    };

    let dpr_ok = (page.device_pixel_ratio - f64::from(request.scale)).abs() <= 0.01;
    let css_ok = (page.css_width - f64::from(request.logical_view.width)).abs() <= 1.0
        && (page.css_height - f64::from(request.logical_view.height)).abs() <= 1.0;
    let pixels_ok = frame.visible_size == request.expected_pixels;

    if dpr_ok && css_ok && pixels_ok {
        AssertionResult::new(
            AssertionStatus::Pass,
            format!(
                "{}x{} visible pixels, CSS {}x{}, DPR {:.2} matched {}x request",
                frame.visible_size.width,
                frame.visible_size.height,
                page.css_width,
                page.css_height,
                page.device_pixel_ratio,
                format_scale(request.scale)
            ),
        )
    } else {
        AssertionResult::new(
            AssertionStatus::Fail,
            format!(
                "requested {}x (expected {}x{}, CSS {}x{}, DPR {:.2}) but observed {}x{} visible pixels, CSS {}x{}, DPR {:.2}",
                format_scale(request.scale),
                request.expected_pixels.width,
                request.expected_pixels.height,
                request.logical_view.width,
                request.logical_view.height,
                request.scale,
                frame.visible_size.width,
                frame.visible_size.height,
                page.css_width,
                page.css_height,
                page.device_pixel_ratio
            ),
        )
    }
}

fn evaluate_import(
    request: &FrameCaseRequest,
    cef: &CefObservation,
    callback_status: AssertionStatus,
    adapter: &AdapterCapabilities,
) -> AssertionResult {
    if request.mode == FrameMode::Software {
        return AssertionResult::new(
            AssertionStatus::Unsupported,
            "software OnPaint delivers CPU pixels rather than a GPU DMA-BUF",
        );
    }
    if callback_status != AssertionStatus::Pass {
        return AssertionResult::new(
            AssertionStatus::Untested,
            "skipped GPU import check because accelerated callback did not pass",
        );
    }
    let Some(frame) = &cef.frame else {
        return AssertionResult::new(AssertionStatus::Untested, "no accelerated frame observed");
    };
    if !adapter.has_hardware_gpu() {
        return AssertionResult::new(
            AssertionStatus::Untested,
            "no hardware Vulkan adapter available to check DMA-BUF import support",
        );
    }
    if !adapter.extensions.external_memory_fd
        || !adapter.extensions.external_memory_dma_buf
        || !adapter.extensions.image_drm_format_modifier
    {
        return AssertionResult::new(
            AssertionStatus::Unsupported,
            "Vulkan adapter lacks required DMA-BUF or DRM format modifier extensions",
        );
    }
    if let Some(modifier) = frame.modifier.as_deref() {
        let Some(vk_format) = cef_to_vk_format_name(&frame.format) else {
            return AssertionResult::new(
                AssertionStatus::Unsupported,
                format!("no Vulkan mapping for CEF format {}", frame.format),
            );
        };
        if let Some(cap) = adapter.modifier_capability(vk_format, modifier) {
            if !cap.supported || !cap.dma_buf_importable {
                return AssertionResult::new(
                    AssertionStatus::Unsupported,
                    format!(
                        "Vulkan adapter does not support DMA-BUF import for {vk_format} modifier {modifier}"
                    ),
                );
            }
            return AssertionResult::new(
                AssertionStatus::Untested,
                format!(
                    "actual DMA-BUF image import is not exercised in Phase 2.1 (adapter advertises {vk_format} modifier {modifier} import with {} plane(s))",
                    cap.plane_count.unwrap_or(0)
                ),
            );
        }
    }
    AssertionResult::new(
        AssertionStatus::Untested,
        "actual DMA-BUF image import is not exercised in Phase 2.1",
    )
}

pub fn cef_to_vk_format_name(cef_format: &str) -> Option<&'static str> {
    match cef_format {
        "RGBA_8888" => Some("R8G8B8A8_UNORM"),
        "BGRA_8888" => Some("B8G8R8A8_UNORM"),
        _ => None,
    }
}

pub fn build_report(
    engine: Option<String>,
    inputs: ReportInputs,
    environment: HostEnvironment,
    adapter: AdapterCapabilities,
    cases: Vec<FrameCaseReport>,
) -> FrameDiagnosticsReport {
    let mut counts = AssertionCounts::default();
    let mut first_failing_case = None;
    let mut first_failing_stage = None;

    for case in &cases {
        if first_failing_case.is_none()
            && let Some(stage) = &case.first_failing_stage
        {
            first_failing_case = Some(case.id.clone());
            first_failing_stage = Some(stage.clone());
        }
        for (_, assertion) in case.assertions.ordered() {
            match assertion.status {
                AssertionStatus::Pass => counts.pass += 1,
                AssertionStatus::Fail => counts.fail += 1,
                AssertionStatus::Unsupported => counts.unsupported += 1,
                AssertionStatus::Untested => counts.untested += 1,
            }
        }
    }

    let summary = ReportSummary {
        total_cases: cases.len(),
        assertion_counts: counts,
        first_failing_case,
        first_failing_stage,
    };

    FrameDiagnosticsReport {
        schema_version: REPORT_SCHEMA_VERSION,
        utc: format_utc_now(),
        engine,
        inputs,
        environment,
        adapter,
        cases,
        summary,
    }
}

pub fn format_summary(report: &FrameDiagnosticsReport, saved_to: Option<&str>) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "omasium frame diagnostics ({})",
        report.engine.as_deref().unwrap_or("engine unavailable")
    );
    let _ = writeln!(
        out,
        "Host: {} · {} · {} B pages · ozone={} · lock={} · fixture={}",
        report.environment.arch,
        report.environment.os.as_deref().unwrap_or("Linux"),
        report.environment.page_bytes,
        report.environment.ozone_platform,
        &report.inputs.lock_sha256[..12.min(report.inputs.lock_sha256.len())],
        &report.inputs.fixture_sha256[..12.min(report.inputs.fixture_sha256.len())],
    );
    let gpu = report.adapter.gpu.as_deref().unwrap_or("unavailable");
    let driver = report
        .adapter
        .driver
        .as_deref()
        .or(report.adapter.driver_info.as_deref())
        .unwrap_or("none");
    let _ = writeln!(
        out,
        "Adapter ({:?}): {} · driver={}{}",
        report.adapter.status,
        gpu,
        driver,
        report
            .adapter
            .reason
            .as_deref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default()
    );
    for cap in &report.adapter.modifier_queries {
        let _ = writeln!(
            out,
            "  Vulkan {} modifier {}: supported={} planes={:?} import={} export={} sampled={} transfer_src={} transfer_dst+sampled={}",
            cap.format,
            cap.modifier,
            cap.supported,
            cap.plane_count,
            cap.dma_buf_importable,
            cap.dma_buf_exportable,
            cap.sampled,
            cap.transfer_src,
            cap.transfer_dst_and_sampled,
        );
    }

    for case in &report.cases {
        let mut metrics = String::new();
        if let Some(reason) = &case.skipped_reason {
            let _ = write!(metrics, "skipped ({reason})");
        } else if let Some(cef) = &case.cef {
            let frame_desc = cef.frame.as_ref().map_or_else(
                || "no frame".to_string(),
                |f| {
                    let mod_str = f
                        .modifier
                        .as_deref()
                        .map(|m| format!(" mod={m}"))
                        .unwrap_or_default();
                    let plane0 = f.planes.first().map_or_else(String::new, |p| {
                        format!(" stride={} offset={} size={}", p.stride, p.offset, p.size)
                    });
                    format!(
                        "{}x{} {} planes={}{}{} {}us",
                        f.visible_size.width,
                        f.visible_size.height,
                        f.format,
                        f.plane_count,
                        plane0,
                        mod_str,
                        f.callback_duration_us
                    )
                },
            );
            let page_desc = cef.page.as_ref().map_or_else(
                || "no page".to_string(),
                |p| {
                    format!(
                        "css={}x{} dpr={:.2} frame=#{}",
                        p.css_width, p.css_height, p.device_pixel_ratio, p.frame_number
                    )
                },
            );
            let _ = write!(
                metrics,
                "actual={} {frame_desc} | {page_desc}",
                cef.actual_callback.as_str()
            );
        }

        let a = &case.assertions;
        let _ = writeln!(
            out,
            "Case {:<17} fixture={} callback={} resolution={} import={} presentation={}  [{}]",
            case.id,
            a.fixture.status.as_str(),
            a.callback.status.as_str(),
            a.resolution.status.as_str(),
            a.import.status.as_str(),
            a.presentation.status.as_str(),
            metrics,
        );
        if let Some(stage) = &case.first_failing_stage
            && let Some((_, detail)) = a.ordered().into_iter().find(|(n, _)| *n == stage)
        {
            let _ = writeln!(out, "  first failing stage: {stage} — {}", detail.detail);
        }
    }

    let c = &report.summary.assertion_counts;
    let _ = writeln!(
        out,
        "Summary: {} cases · pass={} fail={} unsupported={} untested={}{}",
        report.summary.total_cases,
        c.pass,
        c.fail,
        c.unsupported,
        c.untested,
        match (
            &report.summary.first_failing_case,
            &report.summary.first_failing_stage
        ) {
            (Some(case_id), Some(stage)) => format!(" · first failure: {case_id} ({stage})"),
            _ => String::new(),
        }
    );
    if let Some(path) = saved_to {
        let _ = writeln!(out, "Report saved: {path}");
    }
    out
}

pub fn format_utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_unix_utc(secs)
}

pub fn format_unix_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_adapter(hardware: bool, importable: bool) -> AdapterCapabilities {
        if !hardware {
            return AdapterCapabilities::unavailable("no GPU");
        }
        AdapterCapabilities {
            status: AdapterProbeStatus::Available,
            reason: None,
            api: "vulkan".into(),
            gpu: Some("Apple M1 Pro (G13S C0)".into()),
            device_type: Some("integrated_gpu".into()),
            is_software: Some(false),
            vendor_id: Some("0x106b".into()),
            device_id: Some("0x0001".into()),
            driver: Some("Honeykrisp".into()),
            driver_info: Some("Mesa".into()),
            api_version: Some("1.4.300".into()),
            extensions: AdapterExtensions {
                external_memory_fd: true,
                external_memory_dma_buf: true,
                image_drm_format_modifier: true,
                external_semaphore_fd: true,
            },
            sync_file_semaphore: Some(SyncFileCapabilities {
                importable: true,
                exportable: true,
            }),
            modifier_queries: vec![ModifierCapability {
                format: "B8G8R8A8_UNORM".into(),
                modifier: "0x0c00000000000002".into(),
                modifier_name: Some("DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED".into()),
                supported: importable,
                plane_count: importable.then_some(1),
                dma_buf_importable: importable,
                dma_buf_exportable: importable,
                sampled: importable,
                transfer_src: importable,
                transfer_dst_and_sampled: importable,
            }],
        }
    }

    fn sample_page(dpr: f64) -> PageObservation {
        PageObservation {
            ready: true,
            css_width: 800.0,
            css_height: 600.0,
            device_pixel_ratio: dpr,
            frame_number: 2,
            has_select_menu: true,
            corner_count: 4,
        }
    }

    fn sample_accelerated_frame(width: i32, height: i32) -> ObservedFrame {
        ObservedFrame {
            callback: FrameMode::Accelerated,
            visible_size: Extent { width, height },
            coded_size: Some(Extent { width, height }),
            visible_rect: Some(RectReport {
                x: 0,
                y: 0,
                width,
                height,
            }),
            content_rect: Some(RectReport {
                x: 0,
                y: 0,
                width,
                height,
            }),
            dirty_regions: vec![RectReport {
                x: 0,
                y: 0,
                width,
                height,
            }],
            dirty_region_total: 1,
            format: "BGRA_8888".into(),
            plane_count: 1,
            planes: vec![PlaneMetadata {
                stride: (width as u32) * 4,
                offset: 0,
                size: (width as u64) * (height as u64) * 4,
                has_fd: true,
            }],
            modifier: Some("0x0c00000000000002".into()),
            modifier_name: Some("DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED".into()),
            timestamp: Some(12345),
            capture_counter: Some(1),
            callback_duration_us: 42,
            corners_bgra: None,
        }
    }

    #[test]
    fn diagnostic_and_live_layout_agree_on_fractional_extents() {
        let options = CheckFramesOptions::parse(["--size", "777x533", "--scales", "1.25"]).unwrap();
        let request = &options.requests()[0];
        assert_eq!(
            request.expected_pixels,
            Extent {
                width: 972,
                height: 667
            }
        );
    }

    #[test]
    fn phase_2_asahi_2x_experiment_reports_distinct_stage_results() {
        let request = FrameCaseRequest::new(
            FrameMode::Accelerated,
            Extent {
                width: 800,
                height: 600,
            },
            2.0,
            12_000,
        );
        let obs = CefObservation {
            actual_callback: ObservedCallback::Accelerated,
            software_paint_count: 0,
            accelerated_paint_count: 2,
            popup_paint_count: 0,
            screen_info_queries: 2,
            screen_info_scale_returned: Some(2.0),
            page: Some(sample_page(1.0)),
            frame: Some(sample_accelerated_frame(800, 600)),
            wall_ms: 300,
            timed_out: false,
            clean_shutdown: true,
            error: None,
        };
        let case = evaluate_case(request, obs, &sample_adapter(true, true));
        assert_eq!(case.id, "accelerated@2x");
        assert_eq!(case.assertions.fixture.status, AssertionStatus::Pass);
        assert_eq!(case.assertions.callback.status, AssertionStatus::Pass);
        assert_eq!(case.assertions.resolution.status, AssertionStatus::Fail);
        assert_eq!(case.assertions.import.status, AssertionStatus::Untested);
        assert_eq!(
            case.assertions.presentation.status,
            AssertionStatus::Untested
        );
        assert_eq!(case.first_failing_stage.as_deref(), Some("resolution"));
    }

    #[test]
    fn accelerated_request_receiving_only_software_paints_fails_callback() {
        let request = FrameCaseRequest::new(
            FrameMode::Accelerated,
            Extent {
                width: 800,
                height: 600,
            },
            1.0,
            12_000,
        );
        let obs = CefObservation {
            actual_callback: ObservedCallback::Software,
            software_paint_count: 3,
            accelerated_paint_count: 0,
            popup_paint_count: 0,
            screen_info_queries: 1,
            screen_info_scale_returned: Some(1.0),
            page: Some(sample_page(1.0)),
            frame: Some(ObservedFrame {
                callback: FrameMode::Software,
                modifier: None,
                modifier_name: None,
                ..sample_accelerated_frame(800, 600)
            }),
            wall_ms: 250,
            timed_out: false,
            clean_shutdown: true,
            error: None,
        };
        let case = evaluate_case(request, obs, &sample_adapter(true, true));
        assert_eq!(case.assertions.callback.status, AssertionStatus::Fail);
        assert_eq!(case.assertions.resolution.status, AssertionStatus::Untested);
        assert_eq!(case.first_failing_stage.as_deref(), Some("callback"));
    }

    #[test]
    fn unknown_formats_are_never_probed_as_bgra() {
        assert_eq!(cef_to_vk_format_name("UNKNOWN(17)"), None);
        assert_eq!(cef_to_vk_format_name("BGRA_8888"), Some("B8G8R8A8_UNORM"));
        assert_eq!(cef_to_vk_format_name("RGBA_8888"), Some("R8G8B8A8_UNORM"));
    }

    #[test]
    fn unsupported_vulkan_modifier_marks_import_unsupported() {
        let request = FrameCaseRequest::new(
            FrameMode::Accelerated,
            Extent {
                width: 800,
                height: 600,
            },
            1.0,
            12_000,
        );
        let obs = CefObservation {
            actual_callback: ObservedCallback::Accelerated,
            software_paint_count: 0,
            accelerated_paint_count: 1,
            popup_paint_count: 0,
            screen_info_queries: 1,
            screen_info_scale_returned: Some(1.0),
            page: Some(sample_page(1.0)),
            frame: Some(sample_accelerated_frame(800, 600)),
            wall_ms: 200,
            timed_out: false,
            clean_shutdown: true,
            error: None,
        };
        let case = evaluate_case(request, obs, &sample_adapter(true, false));
        assert_eq!(case.assertions.callback.status, AssertionStatus::Pass);
        assert_eq!(case.assertions.resolution.status, AssertionStatus::Pass);
        assert_eq!(case.assertions.import.status, AssertionStatus::Unsupported);
        assert_eq!(case.first_failing_stage, None);
    }

    #[test]
    fn no_gpu_access_marks_accelerated_case_untested() {
        let request = FrameCaseRequest::new(
            FrameMode::Accelerated,
            Extent {
                width: 800,
                height: 600,
            },
            1.0,
            12_000,
        );
        let case = skipped_case(request, "no hardware GPU adapter accessible");
        assert_eq!(case.assertions.fixture.status, AssertionStatus::Untested);
        assert_eq!(case.assertions.callback.status, AssertionStatus::Untested);
        assert_eq!(case.assertions.resolution.status, AssertionStatus::Untested);
        assert_eq!(case.assertions.import.status, AssertionStatus::Untested);
        assert_eq!(
            case.assertions.presentation.status,
            AssertionStatus::Untested
        );
        assert_eq!(case.first_failing_stage, None);
    }

    #[test]
    fn options_parser_validates_modes_scales_size_and_deadline() {
        let opts = CheckFramesOptions::parse([
            "--mode",
            "software",
            "--scales",
            "1,1.25,2",
            "--size",
            "640x480",
            "--deadline-ms",
            "5000",
            "--output",
            "/tmp/frames.json",
            "--json",
        ])
        .unwrap();
        assert_eq!(opts.mode, ModeSelection::Software);
        assert_eq!(opts.scales, vec![1.0, 1.25, 2.0]);
        assert_eq!(
            opts.logical_view,
            Extent {
                width: 640,
                height: 480
            }
        );
        assert_eq!(opts.deadline_ms, 5000);
        assert_eq!(opts.output, Some(PathBuf::from("/tmp/frames.json")));
        assert!(opts.json_stdout);

        for invalid in [
            vec!["--mode", "invalid"],
            vec!["--scales", "0"],
            vec!["--scales", "nan"],
            vec!["--size", "4096x4096", "--scales", "8"],
            vec!["--scales", "0.00001"],
            vec!["--size", "10x10"],
            vec!["--size", "800"],
            vec!["--deadline-ms", "50"],
            vec!["--bogus"],
        ] {
            assert!(CheckFramesOptions::parse(invalid).is_err());
        }
    }

    #[test]
    fn serialized_report_contains_hashes_and_excludes_raw_fds() {
        let request = FrameCaseRequest::new(
            FrameMode::Accelerated,
            Extent {
                width: 800,
                height: 600,
            },
            2.0,
            12_000,
        );
        let obs = CefObservation {
            actual_callback: ObservedCallback::Accelerated,
            software_paint_count: 0,
            accelerated_paint_count: 1,
            popup_paint_count: 0,
            screen_info_queries: 1,
            screen_info_scale_returned: Some(2.0),
            page: Some(sample_page(1.0)),
            frame: Some(sample_accelerated_frame(800, 600)),
            wall_ms: 150,
            timed_out: false,
            clean_shutdown: true,
            error: None,
        };
        let adapter = sample_adapter(true, true);
        let case = evaluate_case(request, obs, &adapter);
        let report = build_report(
            Some("Chromium 158.0.8127.108 · CEF 158.0.7".into()),
            ReportInputs::current(),
            HostEnvironment {
                arch: "aarch64".into(),
                os: Some("Arch Linux ARM".into()),
                kernel: Some("7.3.0".into()),
                page_bytes: 16384,
                desktop: Some("Hyprland".into()),
                session_type: Some("wayland".into()),
                wayland_display_present: true,
                ozone_platform: "wayland".into(),
                drm_render_nodes_accessible: vec!["/dev/dri/renderD128".into()],
            },
            adapter,
            vec![case],
        );
        let json = serde_json::to_string_pretty(&report).unwrap();
        assert_eq!(report.inputs.lock_sha256.len(), 64);
        assert_eq!(report.inputs.fixture_sha256.len(), 64);
        assert!(json.contains("\"has_fd\": true"));
        assert!(!json.contains("\"fd\""));
        assert!(!json.contains("Frame production diagnostic"));
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_797_415_370), "2026-12-16T10:02:50Z");
        assert_eq!(
            drm_modifier_name(0x0100_0000_0000_0001),
            Some("I915_FORMAT_MOD_X_TILED")
        );
        assert_eq!(
            drm_modifier_name(0x0100_0000_0000_0002),
            Some("I915_FORMAT_MOD_Y_TILED")
        );
        assert_eq!(
            drm_modifier_name(0x0100_0000_0000_0006),
            Some("I915_FORMAT_MOD_Y_TILED_GEN12_RC_CCS")
        );
    }
}
