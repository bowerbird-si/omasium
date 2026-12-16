use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const APP: &str = env!("CARGO_BIN_EXE_omasium");

fn check(app: &Path, flag: &str) -> Output {
    Command::new(app)
        .arg(flag)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        // Exercise the packaged runpath without Cargo's library search paths.
        .env_remove("LD_LIBRARY_PATH")
        .output()
        .unwrap()
}

// Test incomplete installs beside the actual build without modifying it.
fn partial_package() -> tempfile::TempDir {
    let dir = tempfile::tempdir_in(Path::new(APP).parent().unwrap()).unwrap();
    fs::hard_link(APP, dir.path().join("omasium")).unwrap();
    dir
}

#[test]
fn missing_helper_gives_build_instructions() {
    let dir = partial_package();
    for flag in ["--check-engine", "--check-frames"] {
        let output = check(&dir.path().join("omasium"), flag);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("cargo build --locked --features cef")
        );
    }
}

#[cfg(feature = "cef")]
#[test]
fn package_reports_the_loaded_versions_and_reads_the_staged_resources() {
    let output = check(Path::new(APP), "--check-engine");
    assert!(output.status.success(), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    for expected in [
        "Chromium 158.0.8127.108 · CEF 158.0.7 · API 15800",
        "chrome-sandbox: API 1",
        "en-US: Cancel",
        "Zygote:",
        "CEF shut down cleanly",
    ] {
        assert!(report.contains(expected), "{report}");
    }
}

#[cfg(feature = "cef")]
#[test]
fn missing_locale_fails_before_initialization() {
    let dir = partial_package();
    let bin = Path::new(APP).parent().unwrap();
    for file in [
        "omasium-cef",
        "libcef.so",
        "icudtl.dat",
        "v8_context_snapshot.bin",
        "resources.pak",
        "chrome_100_percent.pak",
        "chrome_200_percent.pak",
    ] {
        fs::hard_link(bin.join(file), dir.path().join(file)).unwrap();
    }
    let output = check(&dir.path().join("omasium"), "--check-engine");
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("locales/en-US.pak"), "{error}");
}

#[cfg(feature = "cef")]
#[test]
fn software_renderer_paints_the_review_and_shuts_down() {
    let output = check(Path::new(APP), "--check-fixture");
    assert!(output.status.success(), "{output:?}");
    let report = String::from_utf8(output.stdout).unwrap();
    assert!(
        report.contains("review.html: DOM checks passed, 800x600 frame, browser closed"),
        "{report}"
    );
    assert!(report.contains("CEF shut down cleanly"), "{report}");
}

#[cfg(feature = "cef")]
fn check_args(app: &Path, args: &[&str]) -> Output {
    Command::new(app)
        .args(args)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        .env_remove("LD_LIBRARY_PATH")
        .output()
        .unwrap()
}

#[cfg(feature = "cef")]
#[test]
fn check_frames_reports_software_1x_and_marks_headless_accelerated_untested() {
    use omasium::diagnostics::{
        AssertionStatus, FRAMES_FIXTURE_SHA256, FrameDiagnosticsReport, FrameMode, LOCK_SHA256,
        ObservedCallback,
    };

    let out_dir = tempfile::tempdir().unwrap();
    let report_path = out_dir.path().join("frames.json");
    let output = check_args(
        Path::new(APP),
        &[
            "--check-frames",
            "--mode",
            "both",
            "--scales",
            "1",
            "--output",
            report_path.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(output.status.success(), "{output:?}");

    let stdout = String::from_utf8(output.stdout).unwrap();
    let saved = fs::read_to_string(&report_path).unwrap();
    assert_eq!(stdout.trim(), saved.trim());
    assert!(!saved.contains("\"fd\""));
    assert!(!saved.contains("Frame production diagnostic"));
    assert!(!saved.contains("Static typography"));

    let report: FrameDiagnosticsReport = serde_json::from_str(&saved).unwrap();
    assert_eq!(report.inputs.lock_sha256, LOCK_SHA256);
    assert_eq!(report.inputs.fixture_sha256, FRAMES_FIXTURE_SHA256);
    assert_eq!(report.environment.ozone_platform, "headless");
    assert_eq!(report.cases.len(), 2);

    let sw = &report.cases[0];
    assert_eq!(sw.id, "software@1x");
    assert_eq!(sw.assertions.fixture.status, AssertionStatus::Pass);
    assert_eq!(sw.assertions.callback.status, AssertionStatus::Pass);
    assert_eq!(sw.assertions.resolution.status, AssertionStatus::Pass);
    assert_eq!(sw.assertions.import.status, AssertionStatus::Unsupported);
    assert_eq!(sw.assertions.presentation.status, AssertionStatus::Untested);
    assert_eq!(sw.first_failing_stage, None);

    let cef = sw.cef.as_ref().unwrap();
    assert_eq!(cef.actual_callback, ObservedCallback::Software);
    assert!(cef.clean_shutdown);
    let page = cef.page.as_ref().unwrap();
    assert!(page.ready);
    assert!(page.has_select_menu);
    assert_eq!(page.corner_count, 4);
    assert!(page.frame_number >= 2);
    assert_eq!(page.css_width, 800.0);
    assert_eq!(page.css_height, 600.0);
    assert_eq!(page.device_pixel_ratio, 1.0);

    let frame = cef.frame.as_ref().unwrap();
    assert_eq!(frame.callback, FrameMode::Software);
    assert_eq!(frame.visible_size.width, 800);
    assert_eq!(frame.visible_size.height, 600);
    assert_eq!(frame.format, "BGRA_8888");
    assert_eq!(frame.plane_count, 1);
    assert_eq!(frame.planes[0].stride, 3200);
    assert_eq!(frame.planes[0].offset, 0);
    assert_eq!(frame.planes[0].size, 800 * 600 * 4);
    assert!(!frame.planes[0].has_fd);
    let corners = frame.corners_bgra.as_ref().unwrap();
    assert_eq!(corners.top_left, "313ce0ff");
    assert_eq!(corners.top_right, "5b9e2eff");
    assert_eq!(corners.bottom_left, "d27d2dff");
    assert_eq!(corners.bottom_right, "4ec1f2ff");

    let accel = &report.cases[1];
    assert_eq!(accel.id, "accelerated@1x");
    assert!(accel.skipped_reason.is_some());
    assert!(accel.cef.is_none());
    assert_eq!(accel.assertions.fixture.status, AssertionStatus::Untested);
    assert_eq!(accel.assertions.callback.status, AssertionStatus::Untested);
    assert_eq!(
        accel.assertions.resolution.status,
        AssertionStatus::Untested
    );
    assert_eq!(accel.assertions.import.status, AssertionStatus::Untested);
    assert_eq!(
        accel.assertions.presentation.status,
        AssertionStatus::Untested
    );
}
