//! `--check-surface` for Rune, which has no renderer to run without a window: it reports what the
//! GPU offers, and the checks that need pixels read back are marked as not run.
use serde::Serialize;

use crate::frame_protocol::ConsumerCapabilities;

#[derive(Clone, Debug, Serialize)]
pub struct SurfaceCheckReport {
    pub checkerboard: &'static str,
    pub overlay_order: &'static str,
    pub clipping: &'static str,
    pub zero_cpu_upload: &'static str,
    pub gpu_completion_release: &'static str,
    pub dmabuf_import_supported: bool,
    pub cpu_upload_bytes: u64,
    pub frames_submitted: u64,
    pub gpu_completions: u64,
    pub capabilities: ConsumerCapabilities,
    pub notes: Vec<String>,
}

pub fn run_synthetic_checkerboard_check() -> Result<SurfaceCheckReport, String> {
    Err("Rune draws external surfaces only in a window; open omasium://surface-test instead".into())
}
