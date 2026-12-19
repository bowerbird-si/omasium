# Contributing to Omasium

Thank you for your interest in contributing to Omasium!

Questions before you start, or stuck along the way? Ask the Bowerbird community on [Discord](https://bowerbird.si/community).

## Development Prerequisites

Omasium targets native Wayland Linux on two Tier-1 architectures:

- `x86_64` Linux (Wayland / Hyprland / Sway)
- `aarch64` Asahi Linux (16 KiB pages, Apple Silicon Vulkan/DRM)

### Toolchain

The workspace pins its Rust toolchain in [rust-toolchain.toml](rust-toolchain.toml) (`edition = "2024"`). Install `rustfmt` and `clippy` (installed automatically via `rustup`).

### System Libraries (Linux)

- **Arch / Omarchy:** `pkgconf libxkbcommon wayland fontconfig freetype2 vulkan-icd-loader alsa-lib dbus cmake clang`
- **Ubuntu 24.04:** `pkg-config libxkbcommon-dev libwayland-dev libfontconfig1-dev libfreetype-dev libvulkan-dev libasound2-dev libdbus-1-dev cmake clang`

### CEF Engine Cache

The optional `cef` feature builds the isolated `omasium-cef` helper binary. To avoid re-downloading CEF across rebuilds, `.cargo/config.toml` shares `CEF_PATH=target/cef`. You can also export an explicit shared cache path:

```bash
export CEF_PATH=/path/to/shared/target/cef
cargo build --locked -p omasium --features cef --bin omasium-cef
```

## Running Checks Locally

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

For CEF-enabled checks:

```bash
cargo clippy --locked -p omasium --features cef --all-targets -- -D warnings
cargo test --locked -p omasium --features cef
```

## Architecture & Spec Boundaries

Before making structural changes, read:

- [docs/plan.md](docs/plan.md) — Core architectural invariants and engine modularity
- [docs/decisions.md](docs/decisions.md) — Locked design decisions
- [docs/implementation.md](docs/implementation.md) — Phased roadmap and release verification matrix
- [SECURITY.md](SECURITY.md) — Hard trust boundaries (renderer sandbox, Private non-persistence, human-owner-only surfaces, broker `SO_PEERCRED`, Lua sandboxes)

Keep engine-specific CEF code confined to `crates/omasium/src/bin/omasium-cef/` and its typed IPC boundary. Never expose raw Chromium/CEF handles into `omasium-core` or external clients.

## Pull Request Expectations

1. Keep PRs focused and well-scoped.
2. **Visual changes require live Wayland screenshots:** Any PR touching GPUI shell chrome, overlays, panels, Reader Mode, or theming must attach real Wayland screenshots — and a side-by-side **Before | After** table whenever changing existing UI.
3. Never weaken security boundaries (Private isolation, `SO_PEERCRED`, CRX3 verification, Lua sandbox, WebAuthn `rpId` checks).
4. Add unit or integration tests for new behavior and bug fixes.

## Security Issues

Never open a public PR or issue for a security vulnerability. See [SECURITY.md](SECURITY.md) for Private Vulnerability Reporting.
