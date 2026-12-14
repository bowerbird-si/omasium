//! The GPUI process can still start if the optional CEF package fails to load.
use std::process::Command;
use std::{env, io};

fn helper() -> io::Result<Command> {
    let exe = env::current_exe()?.with_file_name("omasium-cef");
    if !exe.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "build the engine helper with `cargo build --locked --features cef`",
        ));
    }
    Ok(Command::new(exe))
}

pub fn version() -> String {
    match helper().and_then(|mut cmd| cmd.arg("--version").output()) {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => "CEF not installed".into(),
        _ => "Unavailable · run --check-engine".into(),
    }
}

pub fn check(fixture: bool) -> io::Result<()> {
    let mut command = helper()?;
    // Keep Chromium's profile, logs and desktop caches disposable even if it
    // aborts. The singleton socket needs a short path on Linux.
    let home = tempfile::Builder::new()
        .prefix("omasium-")
        .tempdir_in("/tmp")?;
    let root = home.path();
    command
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("LANGUAGE", "en_US")
        .env_remove("DISPLAY")
        .args([
            if fixture { "--fixture" } else { "--probe" },
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-sync",
            "--no-first-run",
        ]);
    if env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty()) {
        command.arg("--ozone-platform=wayland");
    } else {
        command.args(["--ozone-platform=headless", "--disable-gpu"]);
    }
    let status = command.status()?;
    if !status.success() {
        return Err(io::Error::other(format!("CEF check failed ({status})")));
    }
    home.close()
}
