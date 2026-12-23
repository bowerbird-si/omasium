//! `omasium-rune`: an experimental Omasium browser shell drawn by anomalyco/rune.
//!
//! It exists to be compared with the GPUI shell, so everything below the chrome is Omasium's own:
//! the tab model (`omasium-core`), the theme (`omasium-omarchy`), the wire format and the shipped
//! `omasium-cef` helper. Only window, layout, input and presentation are Rune's.
#![deny(unsafe_code)]

// The shipped shell's host transport, compiled in place. It is GPUI-free, but lives in the GPUI
// binary, so it can't be a dependency.
#[path = "../../omasium/src/shell"]
#[allow(dead_code)]
mod shell {
    pub mod host_protocol;
}
#[path = "../../omasium/src/engine.rs"]
#[allow(dead_code)]
mod engine;

mod engine_port;
mod icons;
mod keys;
mod page;
mod palette;
mod present;
mod scenes;
mod state;
mod trace;
mod ui;

use rune::{App, AppSpec};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Points the helper at this experiment's own profile.
///
/// It must never open the installed Omasium's: a second Chromium on a live profile corrupts it.
/// Two of these shells can't share one either, so the second gets a disposable profile.
fn isolate_profile() {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::home_dir().map(|h| h.join(".local/share")));
    let profile = std::env::var_os("OMASIUM_RUNE_PROFILE")
        .map(PathBuf::from)
        .or_else(|| base.map(|b| b.join("omasium-rune/cef-profiles")))
        .filter(|p| !in_use(p));
    #[allow(unsafe_code)]
    // SAFETY: called first thing in `main`, before any other thread exists.
    unsafe {
        match profile {
            Some(profile) => std::env::set_var("OMASIUM_CEF_ROOT_CACHE", profile),
            None => std::env::set_var("OMASIUM_EPHEMERAL_CEF", "1"),
        }
    }
}

/// Whether a running Chromium holds `profile` (its lock links to `host-pid`).
fn in_use(profile: &Path) -> bool {
    std::fs::read_link(profile.join("SingletonLock")).is_ok_and(|target| {
        let target = target.to_string_lossy();
        let pid = target
            .rsplit_once('-')
            .and_then(|(_, pid)| pid.parse::<u32>().ok());
        pid.is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists())
    })
}

fn main() {
    isolate_profile();
    trace::start();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Rune's own flags (`--snap`, `--tree`, ...) start with a dash; anything else is a URL.
    let urls: Vec<String> = args
        .iter()
        .take_while(|a| !a.starts_with('-'))
        .cloned()
        .collect();

    let mut spec = AppSpec::new(
        "Omasium · Rune",
        (1280.0, 820.0),
        state::Shell::headless,
        ui::view,
    );
    spec.min_size = Some((480.0, 320.0));
    spec.scenes = scenes::SCENES;
    spec.setup = Some(state::Shell::setup);
    spec.poll = Some(state::Shell::poll);

    let app = if rune::is_headless() {
        App::new(spec)
    } else {
        App::new_with(spec, move || state::Shell::live(urls))
    };
    app.app_id("omasium-rune")
        .on_key_capture(state::Shell::shortcut)
        .on_ime(state::Shell::ime)
        .on_focus(state::Shell::window_focus)
        .on_frame_presented(|_| {
            state::WINDOW_SHOWN.store(true, std::sync::atomic::Ordering::Relaxed);
            trace::once("first_window_frame");
        })
        .on_quit_cleanup(Duration::from_secs(4), |s, _, _| s.shut_down())
        .run();
    trace::finish();
}
