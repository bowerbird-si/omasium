# omasium

A keyboard-first browser for Omarchy, planned for [Bowerbird](https://github.com/bowerbird-si).

**Phase 0.3** adds a repeatable, offscreen Chromium rendering test. The native GPUI window still shows two local pages. Phase 1 will put an interactive web page in that window.

## Run the window

Use a Linux Wayland session with graphics drivers, Fontconfig and libxkbcommon. The workspace pins Rust 1.100.1 and GPUI 0.3.0. On a memory-constrained machine, add `-j 1` after `run` for the first build.

```sh
cargo run --locked
```

Press **Ctrl+L**, type `omasium://about` and press **Enter** to see the detected Chromium and CEF versions, GPUI renderer, window size, scale and font. You can also start there with `cargo run --locked -- omasium://about`. **Tab** moves between the address and the page link. **Esc** restores the current address. **Ctrl+W** or **Ctrl+Q** closes the window.

The window follows Omarchy's palette and font settings. Gruvbox is the fallback. Only `omasium://start` and `omasium://about` resolve. Other addresses stay local and show a message.

## Check Chromium

The default window build skips the Chromium Embedded Framework (CEF) download. Build both binaries once to enable the check. The first ARM64 build downloads a 416 MiB archive and needs several GiB for the unpacked runtime and build output.

```sh
cargo build --locked --features cef -j 1
target/debug/omasium --check-engine
```

The check starts CEF with a disposable profile, verifies the Chromium subprocess and its loaded resources, then shuts down. It uses Wayland when available and a headless software configuration otherwise. It needs Linux procfs access to its own children. No page opens.

The [verification record](docs/implementation.md#phase-02-verification) lists package revisions, checksums and test limits. The helper loads its sibling `libcef.so` directly. No system install or loader configuration is required.

## Reproduce the smoke test

After building with `--features cef`, run `target/debug/omasium --check-fixture`. Chromium opens the embedded [review page](fixtures/review.html) offscreen in a disposable profile. A pass requires the page's DOM checks, an 800 × 600 frame with the expected green border, and a clean browser close. The command accepts no URL.

For the full check, use Linux with Python 3.11+, Git, tar, GNU timeout and the pinned Rust tools.

```sh
CARGO_BUILD_JOBS=1 scripts/smoke --clean
```

`--clean` exports committed HEAD to a temporary directory, builds with an empty target and CEF cache, then removes the export. Cargo can reuse downloaded crate sources. Omit `--clean` to test the current working tree and reuse local builds.

The runner saves a JSON report and logs under `target/smoke/`. It checks formatting, Clippy, the Rust tests and a headless render. In a Wayland session it also runs the fixture with the native display backend. An unavailable display is recorded as **untested**. See the [two-machine record](docs/implementation.md#phase-03-verification) for the hardware and coverage limits.

## Check the build

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
# Include the optional engine tests.
cargo test --locked --workspace --features cef
```

The Rust tests run without a display. The [implementation plan](docs/implementation.md#phase-1-one-live-page) describes the next step.

## Try the design

Open [the screen guide](mockups/index.html) locally in any browser. No build or server is required. Try the [main window](mockups/main.html), [project dropdown](mockups/workspaces.html) or [supervised tab](mockups/agent.html). Pages and interactions use sample data.

## Project documents

- [Product and architecture](docs/plan.md)
- [Feature tree](docs/features.md)
- [Implementation phases and release tests](docs/implementation.md)
- [CLI design](docs/cli.md) and [Lua configuration](docs/configuration.md)
- [Decisions](docs/decisions.md) and [Arc research](docs/arc-research.md)
