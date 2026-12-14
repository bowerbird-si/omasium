# omasium

A keyboard-first browser for Omarchy, planned for [Bowerbird](https://github.com/bowerbird-si).

**Phase 0.2** runs a native Rust and GPUI window with two local pages and an optional Chromium package check. The engine starts on Asahi Linux with 16 KiB pages. Rendering websites in the window is still ahead.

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

## Check the build

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
# Include the optional engine tests.
cargo test --locked --workspace --features cef
```

Tests run without a display. The [Phase 0 checklist](docs/implementation.md#phase-0-build-and-test-baseline) tracks the next step, repeating the tests on clean Asahi and x86_64 builds.

## Try the design

Open [the screen guide](mockups/index.html) locally in any browser. No build or server is required. Try the [main window](mockups/main.html), [project dropdown](mockups/workspaces.html) or [supervised tab](mockups/agent.html). Pages and interactions use sample data.

## Project documents

- [Product and architecture](docs/plan.md)
- [Feature tree](docs/features.md)
- [Implementation phases and release tests](docs/implementation.md)
- [CLI design](docs/cli.md) and [Lua configuration](docs/configuration.md)
- [Decisions](docs/decisions.md) and [Arc research](docs/arc-research.md)
