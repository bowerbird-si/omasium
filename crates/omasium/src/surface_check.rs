//! `--check-surface`: what the shell's GPU path can count on, without opening a window.
//!
//! Rune makes its renderer together with a window, so nothing is drawn here. To see external
//! surfaces drawn, open `omasium://surface-test`.
use serde::Serialize;

use crate::gpu_probe::{LinuxGpuProbeReport, probe_linux_gpu_backend};

#[derive(Clone, Debug, Serialize)]
pub struct SurfaceCheckReport {
    pub drawn: bool,
    pub linux_gpu_probe: LinuxGpuProbeReport,
    pub notes: Vec<&'static str>,
}

pub fn run_surface_check() -> SurfaceCheckReport {
    SurfaceCheckReport {
        drawn: false,
        linux_gpu_probe: probe_linux_gpu_backend(),
        notes: vec!["to see a GPU surface drawn, open omasium://surface-test"],
    }
}
