use std::process::Command;

fn without_display() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_omasium"));
    command
        .env("OMASIUM_DISABLE_BROKER", "1")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY");
    command
}

#[test]
fn help_and_argument_validation_do_not_require_a_display() {
    let help = without_display().arg("--help").output().unwrap();
    assert!(help.status.success());
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(help_stdout.contains("omasium://about"));
    assert!(help_stdout.contains("--check-frames"));

    let frames_help = without_display()
        .args(["--check-frames", "--help"])
        .output()
        .unwrap();
    assert!(frames_help.status.success());
    assert!(String::from_utf8_lossy(&frames_help.stdout).contains("--scales"));

    for args in [
        vec!["file:///etc/passwd"],
        vec!["--unknown-flag"],
        vec!["omasium://start", "extra"],
        vec!["--check-frames", "--unknown-flag"],
        vec!["--check-frames", "--scales", "0"],
    ] {
        let output = without_display().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
    }

    // Desktop `%U` multi-URL arguments are accepted and proceed past CLI parsing
    // (exiting with code 1 only because no Wayland display is attached).
    let multi_url = without_display()
        .args(["https://example.com", "omasium://about"])
        .output()
        .unwrap();
    assert_eq!(multi_url.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&multi_url.stderr).contains("Wayland"));
}

#[test]
fn missing_display_exits_instead_of_opening_an_invisible_window() {
    let mut child = without_display()
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("omasium stayed open with no display");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Wayland"));
}

#[test]
fn check_surface_verifies_synthetic_checkerboard_without_display() {
    let output = without_display().arg("--check-surface").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["checkerboard"], "pass");
    assert_eq!(report["overlay_order"], "pass");
    assert_eq!(report["clipping"], "pass");
    assert_eq!(report["zero_cpu_upload"], "pass");
    assert_eq!(report["gpu_completion_release"], "pass");
    assert_eq!(report["cpu_upload_bytes"], 0);
}
