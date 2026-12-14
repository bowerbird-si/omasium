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
    let output = check(&dir.path().join("omasium"), "--check-engine");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cargo build --locked --features cef")
    );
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
