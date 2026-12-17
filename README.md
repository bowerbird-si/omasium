# omasium

Omasium is a keyboard-first Wayland browser for Omarchy, built with Rust, GPUI and Chromium. The project lives at [bowerbird-si/omasium](https://github.com/bowerbird-si/omasium).

The prototype displays one interactive Chromium page in a native GPUI window. You can read a journal, follow a link, fill in a note and go back. All web documents are bundled with Omasium. Public web browsing is still disabled.

## Run the window

Use a Linux Wayland session with graphics drivers, Fontconfig and libxkbcommon. The workspace pins Rust 1.100.1 and GPUI 0.3.0. Build both executables before launching. The first ARM64 build downloads a 416 MiB CEF archive and needs several GiB for the unpacked runtime and build output.

```sh
cargo build --locked --features cef -j 1
target/debug/omasium
```

Open **Write a note** with a click or **Tab** then **Enter**. Type a heading, press **Tab** to write the note and use **Tab** then **Enter** to keep it on this page. The form has no server or persistent storage. The engine uses a disposable profile.

| Key | Action |
| --- | --- |
| Ctrl+L | Select the address. Enter opens it and Esc cancels the edit. |
| Alt+Left / Alt+Right | Go back or forward in Chromium history. |
| Ctrl+R / F5 | Reload the page, including after a renderer exit. |
| Ctrl+= / Ctrl+- / Ctrl+0 | Zoom in, zoom out or reset page zoom. |
| Ctrl+B / Ctrl+Shift+I | Toggle the local page rail or geometry inspector. |
| Ctrl+K | Choose a local page with ↑ ↓ or Tab and press Enter. Esc dismisses. |
| Ctrl+Shift+D | Open a test dialog that suspends page input. |
| F11 | Toggle window fullscreen. |
| Ctrl+W / Ctrl+Q | Close the window and shut down the helper. |

The browser follows Omarchy’s palette and font settings with Gruvbox as the fallback. The address field accepts `omasium://journal/`, `omasium://draft/`, `omasium://geometry/`, `omasium://controls/`, `omasium://start` and `omasium://about`. You can also pass an address at launch. About reports the Chromium and CEF versions, GPUI renderer, window size, scale and font. Opening either native page ends the temporary Chromium session.

For a shell-only build, `cargo run --locked` skips the engine download. The window detects an existing sibling `omasium-cef` executable at launch. Without one it opens Start. Rebuild both binaries together after changing the page transport.

## Check Chromium

After the build above you can check the Chromium Embedded Framework (CEF) package separately.

```sh
target/debug/omasium --check-engine
```

The check starts CEF with a disposable profile, verifies the Chromium subprocess and its loaded resources, then shuts down. It uses Wayland when available and a headless software configuration otherwise. It needs Linux procfs access to its own children. No page opens.

The [verification record](docs/implementation.md#phase-02-verification) lists package revisions, checksums and test limits. The helper loads its sibling `libcef.so` directly. No system install or loader configuration is required.

## Check frame production

Build with `--features cef` and run the opt-in offscreen diagnostic.

```sh
target/debug/omasium --check-frames --output target/frame-diagnostics.json
```

This runs the embedded [frame fixture](fixtures/frames.html) in disposable software and shared-texture sessions at 1×, 1.25× and 2×. It opens no GPUI window. Use `--check-frames --help` to select modes, scales, logical size, deadline and JSON output.

Read [the verification record](docs/phase-2.md#21-make-frame-production-observable) to interpret the results. Exit 0 allows untested or unsupported stages. A failed assertion writes the report and exits 1. Setup and output errors also exit 1. Invalid arguments exit 2.

## Reproduce the smoke test

After building with `--features cef`, run `target/debug/omasium --check-fixture`. Chromium opens the embedded [review page](fixtures/review.html) offscreen in a disposable profile. A pass requires the page's DOM checks, an 800 × 600 frame with the expected green border, and a clean browser close. The command accepts no URL.

For the full check, use Linux with Python 3.11+, Git, tar, GNU timeout and the pinned Rust tools.

```sh
CARGO_BUILD_JOBS=1 scripts/smoke --clean
```

`--clean` exports committed HEAD to a temporary directory, builds with an empty target and CEF cache, then removes the export. Cargo can reuse downloaded crate sources. Omit `--clean` to test the current working tree and reuse local builds.

The runner saves a JSON report and logs under `target/smoke/`. It checks formatting, Clippy, the Rust tests and a headless render. In a Wayland session it also runs the fixture with the native display backend. An unavailable display is recorded as **untested**. See the [two-machine record](docs/implementation.md#phase-03-verification) for the hardware and coverage limits.

## Test the interactive window

After building both executables, run `scripts/live-smoke` on Linux with Python 3.11+, Sway, swaymsg, wtype and grim. It creates a private headless Wayland display, a temporary home and a separate process session for each window. It sends input only there. The second run deliberately terminates one of its own test renderers and checks recovery.

The [Phase 1 record](docs/implementation.md#phase-1-verification) explains the sandbox observations and timing method. Logs, screenshots and a JSON report are saved under `target/live-smoke/`. The runner needs procfs access to its child processes and a kernel supporting pidfds and unprivileged user namespaces.

## Test overlays and pointer input

Open `target/debug/omasium omasium://controls/`. Press Ctrl+K and click Target A through the darkened backdrop. The palette should close and the fixture’s `a` count should stay at zero. Click Target A again and the count should become one. Open the rail with Ctrl+B and click the same target at its new position. The count should become two.

Use the bottom menu to check clipping and selection. Repeat with the inspector open and at a different output scale. The [automated helper tests](crates/omasium/tests/pointer_popup.rs) run with `cargo test --locked --features cef --test pointer_popup`.

## Test text input

After a CEF build, run `scripts/input-smoke` with Python 3.11+, Sway, swaymsg, wtype, wl-clipboard, dbus-daemon, Fcitx5 and its Mozc add-on. The test starts its own Wayland display, session bus and input method in a temporary home. It uses bundled pages and the private clipboard.

The test covers single insertion, address and overlay focus, keyboard palette navigation, Ctrl+Space, Japanese cancellation and conversion, scale changes, cut and paste, and emoji deletion. [The input verification record](docs/phase-2.md#26-keyboard-text-input-and-clipboard) describes the manual checks and current limits.

## Record a demo video

Run `scripts/record-demo` (requires `wf-recorder`, `ffmpeg`, `sway`, and `wtype`) to capture an X-ready 1080p 60 fps H.264 (`yuv420p`, `+faststart`) MP4 under `target/demos/`:

```sh
# Automated 120 Hz Wikipedia inertia scroll + GPU Inspector + omnibox showcase
scripts/record-demo

# Automated inertia scroll showcase on any URL
scripts/record-demo https://en.wikipedia.org/wiki/Linux

# Interactive capture of the live Omasium window on Hyprland (Ctrl+C or close window to finish)
scripts/record-demo --live https://en.wikipedia.org/wiki/Rust_(programming_language)
```

## Check the build

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
# Include the optional engine tests.
cargo test --locked --workspace --features cef
```

The Rust tests run without a display. The [Phase 2 plan](docs/phase-2.md) covers the Asahi GPU experiment, HiDPI rendering, input and accessibility.

## Try the design

Open [the screen guide](mockups/index.html) locally in any browser. No build or server is required. Try the [main window](mockups/main.html), [project dropdown](mockups/workspaces.html) or [supervised tab](mockups/agent.html). Pages and interactions use sample data.

## Project documents

- [Product and architecture](docs/plan.md)
- [Feature tree](docs/features.md)
- [Implementation phases and release tests](docs/implementation.md)
- [Phase 2 · Wayland rendering and input](docs/phase-2.md)
- [CLI design](docs/cli.md) and [Lua configuration](docs/configuration.md)
- [Decisions](docs/decisions.md) and [Arc research](docs/arc-research.md)
