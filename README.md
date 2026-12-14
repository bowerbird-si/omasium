# omasium

A keyboard-first browser for Omarchy, planned for [Bowerbird](https://github.com/bowerbird-si).

Start with a page and a collapsible tab rail. Workspaces are optional and share the Main profile unless you assign another account. External tools can request access through the `omasium` CLI. You can watch their tabs, take over or disconnect.

**Design stage.** The product plan and HTML mockups are ready. There is no native browser build yet.

## Try the design

Open [the screen guide](mockups/index.html) locally in any browser. No build or server is required. Try the [main window](mockups/main.html), [project dropdown](mockups/workspaces.html) or [supervised tab](mockups/agent.html). Pages and interactions use sample data.

## First milestone

Open a Rust and GPUI window on native Wayland with a local placeholder page. Verify keyboard focus, resizing, display scaling and clean shutdown. Then bring up Chromium through CEF in that same window. The [Phase 0 checklist](docs/implementation.md#phase-0-build-and-test-baseline) tracks both x86_64 and Apple Silicon running Asahi Linux with 16 KiB pages.

## Project documents

- [Product and architecture](docs/plan.md)
- [Feature tree](docs/features.md)
- [Implementation phases and release tests](docs/implementation.md)
- [CLI design](docs/cli.md) and [Lua configuration](docs/configuration.md)
- [Decisions](docs/decisions.md) and [Arc research](docs/arc-research.md)
