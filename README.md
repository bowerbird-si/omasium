<div align="center">

<img src="packaging/omasium.svg" width="84" alt="Omasium" />

<h1>Omasium</h1>

<p><strong>A keyboard-first Wayland browser for Omarchy: a native Rust shell drawn by Rune, around an isolated Chromium 158 engine.</strong></p>

<p>
  <a href="https://github.com/bowerbird-si/omasium/actions/workflows/ci.yml"><img src="https://github.com/bowerbird-si/omasium/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI status" /></a>
  <a href="https://github.com/bowerbird-si/omasium/actions/workflows/security.yml"><img src="https://github.com/bowerbird-si/omasium/actions/workflows/security.yml/badge.svg?branch=main" alt="Security status" /></a>
  <a href="https://github.com/bowerbird-si/omasium/actions/workflows/cef-freshness.yml"><img src="https://github.com/bowerbird-si/omasium/actions/workflows/cef-freshness.yml/badge.svg?branch=main" alt="CEF Freshness status" /></a>
  <br />
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/Rust-1.100.1%20%C2%B7%20Edition%202024-88c0d0?style=flat-square&logo=rust&logoColor=e5e9f0&labelColor=111317" alt="Rust 1.100.1, Edition 2024" /></a>
  <a href="docs/phase-2-4-results.md"><img src="https://img.shields.io/badge/Engine-CEF%20158%20%C2%B7%20Wayland%20DMA--BUF-88c0d0?style=flat-square&labelColor=111317" alt="Engine: CEF 158, Wayland DMA-BUF" /></a>
  <a href="#install--build"><img src="https://img.shields.io/badge/Targets-Linux%20x86__64%20%C2%B7%20Asahi%20ARM64-88c0d0?style=flat-square&logo=linux&logoColor=e5e9f0&labelColor=111317" alt="Targets: Linux x86_64, Asahi ARM64" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-88c0d0?style=flat-square&labelColor=111317" alt="License: MIT" /></a>
  <a href="https://github.com/bowerbird-si/omasium/stargazers"><img src="https://img.shields.io/github/stars/bowerbird-si/omasium?style=flat-square&color=88c0d0&labelColor=111317" alt="GitHub stars" /></a>
</p>

<p>
  <a href="#features">Features</a> ·
  <a href="#screenshots">Screenshots</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#install--build">Install &amp; Build</a> ·
  <a href="#automation">Automation</a> ·
  <a href="#security">Security</a> ·
  <a href="https://bowerbird.si/community">Community</a>
</p>

<img src="docs/images/rune-shell.png" width="100%" alt="Two Omasium windows on Wayland: a page with the tab rail on the left and the About panel on the right, and two pages side by side in a split" />

<sub>The shell, captured live on Wayland (Asahi ARM64, Omarchy theme). The pages are Chromium.</sub>

</div>

<br />

Omasium is a browser for people who live in Hyprland. The window, tab rail, palette, panels and reader are native Rust, drawn by [Rune](https://github.com/anomalyco/rune). Web pages run in a separate `omasium-cef` process and arrive in the compositor as GPU buffers, so the browser looks and behaves like the rest of an Omarchy desktop while sites still get a current Chromium.

> [!NOTE]
> **Pre-1.0 and moving fast.** Omasium is open source under the [MIT License](LICENSE), shipping Linux `x86_64` and `aarch64` builds on [GitHub Releases](https://github.com/bowerbird-si/omasium/releases) alongside [building from source](#install--build). Every workspace crate is linked live into the shipped binaries; see the [crate map](#crate-map).

## Features

**New in v0.5.1** · Scoped external **Organize tabs and folders** grant (`organization.snapshot`, `folder.*`, `tab.move`, atomic `organization.apply`/`undo`) · Background agent tab control without stealing focus or warping the cursor · Visual agent tab indicator, iframe/OOPIF automation, KVM keyboard fix & 24h persistent session approvals

**New in v0.5.0** · A new window drawn with [Rune](docs/rune.md): framed pages, gliding tab highlight, real switches · Asks before a link opens another app

**New in v0.4.4** · Multi-plane DMA-BUF & zero-link Vulkan GPU probing · Full 2D VT/Kitty Agent terminal (`Ctrl+Alt+A`) · Headless Chrome inspection (`shell.ui_tree`, `--dump-chrome-tree`) · Open link in background tab & VRT NWS live theming

**New in v0.4.3** · [Sign in with a popup](docs/implementation-status.md#sign-in-popups)

**New in v0.4.2** · [Keep windows and restore profiles](docs/implementation-status.md#updates-and-profile-rollback) · [Tab icons, drag and undo, site data](docs/implementation-status.md#tab-icons-moves-and-site-data) · [Recover after a crash](docs/implementation-status.md#recover-windows)

See the [v0.5.1 implementation status](docs/implementation-status.md) for what has been tested since v0.3.0 and what still needs work.

<table>
<tr>
<td width="50%" valign="top">

**Native shell, zero-copy pages**

`omasium` is a [Rune](docs/rune.md) window. Pages render in `omasium-cef` (CEF 158.1.1 with the Chromium sandbox enabled) and cross the process boundary as DMA-BUFs over a private `SOCK_SEQPACKET` channel. Rune imports them on the device it draws with, so no full frame is copied through the CPU (`cpu_upload_bytes=0`). Without DMA-BUF import it falls back to software paint.

</td>
<td width="50%" valign="top">

**At home on Omarchy**

Chrome colors, spacing and fonts follow the active Omarchy theme and Fontconfig, and reapply live when you switch themes. Workspaces sit at the top of a collapsible tab rail with two-pane split view, multi-window (`Ctrl+N`), floating Little Omasium Peek (`Ctrl+Alt+O`, `app_id=omasium-peek`), and a floating video or tab (`Ctrl+Alt+P`, `app_id=omasium-pip`). Tab Overview and the Archive take the whole viewport instead of a cramped popup, one palette handles switching, navigation and commands, and 1-click `xdg-open` routing, MPRIS2 controls, and Wayland `text/uri-list` download drag-out come from the same desktop bridge.

</td>
</tr>
<tr>
<td width="50%" valign="top">

**Reader and Styler**

Use `Ctrl+Alt+R` for native Reader and the palette icon beside it for Styler. Styler applies Omarchy colors to the live website. Leaving Reader reveals that same Chromium page, including its form values and scroll position. Use **Refresh** to capture changes in Reader.

Click the typeface name in the Reader toolbar or beside the active Styler icon to cycle **Sans → Serif → Mono**. The command palette offers **Cycle typeface** too. Choose separate defaults under **Settings → Reader**. Code and raw Markdown stay monospace.

Both start in manual mode. In **Settings → Reader**, enable either feature automatically for Wikipedia articles, Hacker News lists and discussions, and supported news pages.

News coverage includes VRT NWS, De Tijd, L’Echo, De Morgen, HLN, NOS, NU.nl, Tweakers, BBC News and The Guardian. Styler recognizes front pages and article URLs. Automatic Reader leaves front pages live and checks for sustained article text. It uses the current rendered document and does not sign in or dismiss consent or subscription prompts.

In the **About** panel, cycle each site preference through **Use global**, **Always** and **Never**. Reader checks suitability on navigation. A manual toggle lasts for the current document. Private site choices expire with the session.

Reader mode is drawn by the shell from a Markdown AST. `omasium-extract` converts page HTML to Markdown with dedicated Wikipedia and Hacker News adapters and pruning tuned for single-page apps, then the shell renders it with an outline, Article and Full scopes, and one-chord Markdown copy. The redesigned right panel holds a two-line semantic tile deck (`About · Note · Read · Saved · History · Downloads · Agent`) and maximizes into a single-row workspace.

</td>
<td width="50%" valign="top">

**Shield, passkeys, vault & RAM engine**

`omasium-shield` runs Brave's `adblock-rust` behind an `ArcSwap` inside the engine process with an interactive Element Zapper. For phone or security-key sign-in use Chromium’s separate **Passkeys & Security Keys** window. The [passkey guide](docs/auth-extensions.md#42-phone-and-security-key-sign-in) covers older builds that leave an iPhone on “Connecting.” `omasium-vault` passes through to 1Password, Bitwarden, KeePassXC or `pass` via a zero-storage GPUI Vault picker (`Ctrl+Shift+\`), while `omasium-extensions` verifies CRX3 signatures and `omasium-ram` tracks Linux PSI, zram, and cgroup v2 headroom live.

</td>
</tr>
<tr>
<td width="50%" valign="top">

**Human-owned agent trust & supervision**

The shell exposes a local broker socket (`0600`, `SO_PEERCRED` same-UID check) consumed by `omasium-ctl` and `omasium-mcp` through one action catalog. External clients can never self-approve grants or touch notes, vault, passkeys, or Private sessions. Browser-owned GPUI trust sheets handle **Pairing Consent**, **Lend This Tab** (live credential redaction preview + one-shot / 10-minute loan), **Private Hand-off** (suspending all external commands during 2FA/login), a 30 px **Connected Tab Supervision Banner**, and an atomic Hyprland/Quickshell `bar-chip.json` feed.

</td>
<td width="50%" valign="top">

**In-process automation & local-first sync**

`omasium-automation` drives live CEF tabs over an internal in-process DevTools bridge (zero `--remote-debugging-port` or TCP listener) with Playwright-grade 5-step actionability, ARIA `@eN` snapshots, and sandboxed Lua 5.4 workflows (`omasium-ctl run`). `omasium-sync` merges bookmarks, pins, workspaces, reading list, and notes with HLC CRDTs over a local synced folder (`omasium-ctl sync`) with optional encrypted bundles.

</td>
</tr>
</table>

`omasium-vault` deserves its own line: Omasium stores zero passwords. Press `Ctrl+Shift+\` to open the native Vault picker backed by 1Password, Bitwarden, KeePassXC, or `pass` with strict browser-process origin matching, or run `omasium-ctl setup vault` for read-only diagnostics.

## Screenshots

All captures are real Wayland sessions at 1440×900, not mockups. They were taken before the shell moved to [Rune](docs/rune.md), so its look differs a little.

| Command palette · `Ctrl+K` / `Ctrl+T` | Reader mode · `Ctrl+Alt+R` |
| :---: | :---: |
| ![Command palette opened in new-tab mode](https://raw.githubusercontent.com/bowerbird-si/omasium/c526a4f41df0a37136a98e080652fae9427dbaeb/pr-31/06-command-palette.png) | ![Native GPUI reader mode with Reader, Markdown and Live page modes and an Outline toggle](https://raw.githubusercontent.com/bowerbird-si/omasium/c526a4f41df0a37136a98e080652fae9427dbaeb/pr-31/05-reader-mode-with-outline.png) |
| One palette for tabs, history, bookmarks and commands. `Ctrl+T` opens it in new-tab mode, and `Esc` leaves no stray empty tab. | The article as native text, with Reader, Markdown and Live page modes and an Outline toggle for the table of contents. |

| Passkey UI preview | Tab Overview · `Ctrl+Shift+A` |
| :---: | :---: |
| ![Native passkey modal with a hybrid QR code and a USB security key option](https://raw.githubusercontent.com/bowerbird-si/omasium/c526a4f41df0a37136a98e080652fae9427dbaeb/pr-34/01-passkey-qr.png) | ![Full-viewport tab overview grid with search and filters](https://raw.githubusercontent.com/bowerbird-si/omasium/c526a4f41df0a37136a98e080652fae9427dbaeb/pr-31/08-tab-overview.png) |
| Preview only. Scan the live code in Chromium’s separate dialog. | Every tab and pin as a searchable, filterable grid you can drive with the arrow keys. |

| Archive · `Ctrl+H` / `Ctrl+J` | Redesigned right panel · `Ctrl+Alt+B` |
| :---: | :---: |
| ![Full-page archive listing visits by day](https://raw.githubusercontent.com/bowerbird-si/omasium/c526a4f41df0a37136a98e080652fae9427dbaeb/pr-31/07-unified-archive.png) | ![Redesigned right panel with two-line semantic tile deck and Shield, RAM, Sync and Extensions controls](https://raw.githubusercontent.com/bowerbird-si/omasium/2b487910252ffff6e6dc46e5f59fe126c8bc7251/pr-panel-redesign/01-about-after.png) |
| Visits, reading list, bookmarks, notes and downloads in one searchable full-page view, grouped by day. | Two-line semantic tile deck (`About · Note · Read · Saved · History · Downloads · Agent`), with live Shield, RAM, Sync and Routing disclosures. |

| Little Omasium Peek · `Ctrl+Alt+O` | Floating tab · `Ctrl+Alt+P` |
| :---: | :---: |
| ![Floating Little Omasium Peek window with app_id omasium-peek over the main browser](https://raw.githubusercontent.com/bowerbird-si/omasium/2b487910252ffff6e6dc46e5f59fe126c8bc7251/pr-wave4/02-little-omasium-peek.png) | ![Floating tab window with app_id omasium-pip over the main browser](https://raw.githubusercontent.com/bowerbird-si/omasium/2b487910252ffff6e6dc46e5f59fe126c8bc7251/pr-wave4/03-floating-pip-over-browser.png) |
| Ephemeral floating quick-view window (`omasium-peek`) with `Ctrl+O` to promote into your main workspace. | A playing top-level video fills the floating window when eligible. Other pages float as a whole tab. Return with `Ctrl+O`. |

| Lend this tab (live redaction) | Connected agent supervision banner |
| :---: | :---: |
| ![Browser-owned Lend This Tab modal previewing live redacted text and token stripping badges](https://raw.githubusercontent.com/bowerbird-si/omasium/2b487910252ffff6e6dc46e5f59fe126c8bc7251/pr-wave5/01-lend-tab-modal.png) | ![30 px Connected Tab Supervision Banner with Working status, Take Over, Private Step and Disconnect controls](https://raw.githubusercontent.com/bowerbird-si/omasium/2b487910252ffff6e6dc46e5f59fe126c8bc7251/pr-wave5/02-connected-agent-banner.png) |
| Preview the exact text shared with an external agent before approving — bearer tokens, cookies and passwords are stripped automatically. | Appears strictly when an external agent attaches to a tab, with 1-click Take Over, Private Step (2FA hand-off), and Disconnect. |

## Keyboard

Every surface is reachable without a pointer. `Ctrl+?` shows this list in the app.

<table>
<tr>
<td width="56%" valign="top">

| Keys | Action |
| --- | --- |
| <kbd>Ctrl</kbd> <kbd>K</kbd> | Command palette |
| <kbd>Ctrl</kbd> <kbd>T</kbd> | New tab (palette in new-tab mode) |
| <kbd>Ctrl</kbd> <kbd>L</kbd> | Edit the address |
| <kbd>Ctrl</kbd> <kbd>Tab</kbd> | Most recent tab; hold to cycle |
| <kbd>Ctrl</kbd> <kbd>1–9</kbd> / <kbd>Alt</kbd> <kbd>1–9</kbd> | Select tab / workspace |
| <kbd>Ctrl</kbd> <kbd>⇧</kbd> <kbd>J</kbd> | Workspace switcher |
| <kbd>Ctrl</kbd> <kbd>⇧</kbd> <kbd>A</kbd> | Tab Overview |
| <kbd>Ctrl</kbd> <kbd>H</kbd> / <kbd>Ctrl</kbd> <kbd>J</kbd> | Archive / Downloads |
| <kbd>Ctrl</kbd> <kbd>⇧</kbd> <kbd>B</kbd> | Toggle the tab rail |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>B</kbd> | Toggle the right panel |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>E</kbd> | Maximize the right panel |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>N</kbd> / <kbd>A</kbd> | Note tab / Agent tab |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>R</kbd> | Reader mode |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>M</kbd> / <kbd>Ctrl</kbd> <kbd>⇧</kbd> <kbd>M</kbd> | Raw Markdown / copy Markdown |
| <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>D</kbd> / <kbd>Ctrl</kbd> <kbd>D</kbd> | Save to Reading List / bookmark |
| <kbd>Ctrl</kbd> <kbd>F</kbd> / <kbd>F12</kbd> | Find in page / docked DevTools |
| <kbd>Ctrl</kbd> <kbd>⇧</kbd> <kbd>\\</kbd> | Zero-storage Vault autofill picker |
| <kbd>Ctrl</kbd> <kbd>N</kbd> / <kbd>Ctrl</kbd> <kbd>Alt</kbd> <kbd>O</kbd> / <kbd>P</kbd> | New window / Little Omasium Peek / Floating tab |
| <kbd>Ctrl</kbd> <kbd>W</kbd> / <kbd>Ctrl</kbd> <kbd>⇧</kbd> <kbd>T</kbd> | Close tab / reopen it |
| <kbd>F6</kbd> / <kbd>⇧</kbd> <kbd>F6</kbd> | Cycle focus: rail, page, panel |

</td>
<td width="44%" valign="top">

<img src="https://raw.githubusercontent.com/bowerbird-si/omasium/c526a4f41df0a37136a98e080652fae9427dbaeb/pr-31/09-shortcut-guide.png" alt="In-app keyboard shortcut guide opened with Ctrl+?" />

<sub>The in-app guide (`Ctrl+?`), including the per-site switch that passes `Ctrl+K` through to the page.</sub>

Holding `Ctrl` for 180 ms reveals tab numbers in the rail. `Ctrl+Space` is deliberately left unbound for input methods. Configuration lives in `~/.config/omasium/config.lua`; see [Lua configuration](docs/configuration.md).

</td>
</tr>
</table>

## Architecture

Two processes, one direction of trust. The shell owns every pixel of chrome and every decision; the engine helper owns Chromium and nothing else.

```mermaid
flowchart LR
  subgraph clients["Local clients"]
    ctl["omasium-ctl"]
    mcp["omasium-mcp<br/>MCP over stdio"]
    agent["Agent tab<br/>PTY"]
  end
  subgraph shell["omasium · Rune shell"]
    broker["Broker socket<br/>0600 · SO_PEERCRED"]
    ui["Rail · palette · panel · reader"]
    comp["Rune compositor<br/>DMA-BUF import"]
  end
  subgraph helper["omasium-cef · Chromium 158"]
    cef["CEF browser<br/>sandboxed renderers"]
    shield["omasium-shield"]
  end
  ctl --> broker
  mcp --> broker
  agent --> broker
  broker --> ui
  ui -- "typed host protocol" --> cef
  cef -- "DMA-BUF frames via SCM_RIGHTS" --> comp
  shield --- cef
```

CEF-specific code stays inside `crates/omasium/src/bin/omasium-cef/` behind a typed IPC boundary. No raw Chromium handle reaches the core model or an external client.

### Crate map

A workspace of 26 crates, Rust 1.100.1, Edition 2024. **Linked into** shows which shipped binary uses the crate today.

| Crate | What it does | Linked into |
| --- | --- | --- |
| `omasium` | The shell, compositor, input, accessibility; also builds the `omasium-cef` helper (feature `cef`) | `omasium`, `omasium-cef` |
| `rune-gpui/*` | Five crates that offer GPUI's interface to the views and draw it with [Rune](docs/rune.md) | `omasium` |
| `omasium-cli` | The `omasium-ctl` client: catalog discovery, live calls, config, extract, notes, diagnostics | `omasium-ctl` |
| `omasium-mcp` | Optional MCP stdio adapter over the action catalog and broker | `omasium-mcp` |
| `omasium-engine` | Engine-neutral contract and a fake engine for tests | all |
| `omasium-core` | Browser state: tabs, windows, workspaces, profiles, splits, lifecycle | all |
| `omasium-protocol` | Action catalog, discovery and wire types | all |
| `omasium-broker` | Unix-socket IPC, pairing tokens, scoped grants, dispatch | all |
| `omasium-config` | Sandboxed Lua 5.4 `config.lua`, schema and defaults | shell, ctl |
| `omasium-store` | SQLite persistence: WAL, FTS5, HLC timestamps, session snapshots | shell |
| `omasium-extract` | HTML to Markdown: article, full and selection modes | shell, ctl |
| `omasium-library` | Bookmarks, Reading List, Netscape HTML import and export | shell |
| `omasium-notes` | Owner-only Markdown page and workspace notes | shell, ctl |
| `omasium-shield` | `adblock-rust` engine, cosmetics, scriptlets, URL hygiene | `omasium-cef` |
| `omasium-webauthn` | Passkey ceremonies: caBLE v2, CTAP2 over `hidraw`, QR matrix | shell |
| `omasium-routing` | External-link pipeline: URL hygiene, OAuth callback guard, `routing.toml` rules | shell, ctl |
| `omasium-omarchy` | Hyprland IPC, appearance, MPRIS2, launcher and `bar-chip.json` status hooks | shell |
| `omasium-vault` | Zero-storage passthrough to 1Password / Bitwarden / KeePassXC / `pass` | shell, ctl |
| `omasium-automation` | Internal CEF CDP locators, 5-step actionability, sandboxed Lua 5.4 workflows | shell, ctl |
| `omasium-extensions` | MV3 lifecycle, CRX3 signature verification, native messaging projection | shell |
| `omasium-ram` | Live PSI, zram and cgroup v2 pressure engine, tab freezing & RAM telemetry | shell |
| `omasium-sync` | Local-first HLC CRDT op-log, synced folder transport & encrypted bundles | shell, ctl |

## Install & Build

Use **Ctrl+K** and type `>Check for updates`, or run `omasium --check-updates`. This contacts GitHub only on request. The check compares stable releases and leaves your installation untouched. Use `>Open Omasium releases` for downloads.

Choose a [Linux release](https://github.com/bowerbird-si/omasium/releases) for `x86_64` or `aarch64`. Each includes the browser, `omasium-ctl` and `omasium-mcp`. See the [changelog](CHANGELOG.md) for version details.

Choose one installation method for daily use. Installing a portable copy alongside a distribution package adds a second launcher, **Omasium (local)**. Both use the same default profile. To update a system installation, keep using its package manager.

### Arch Linux and Omarchy

Until the AUR listing is live, download the checksummed recipe from a release in an empty directory. Review it before running `makepkg`.

```sh
gh release download v0.5.1 -R bowerbird-si/omasium -p PKGBUILD -p SHA256SUMS.txt
gh attestation verify SHA256SUMS.txt -R bowerbird-si/omasium &&
  grep '  PKGBUILD$' SHA256SUMS.txt | sha256sum -c - &&
  makepkg -si
```

**Native H.264 and AAC, including X videos.** To use [Magnetite CEF 160](https://github.com/magnetite-browser/magnetite-cef/releases/tag/160.1.0-3), replace the final `makepkg -si` above with `OMASIUM_MEDIA_ENGINE=magnetite makepkg -si`. The recipe downloads a separately maintained Chromium build and checks its pinned SHA-256, sandbox, and playback before packaging. The choice applies to all tabs. The recipe retains the engine choice from the installed Arch package on upgrades. Use `OMASIUM_MEDIA_ENGINE=stock` to explicitly select stock CEF. Back up your closed browser profile before switching engines. See the [media guide](docs/media-playback-plan.md#using-the-optional-media-engine) for requirements and profile precautions.

Once published, install from the AUR with `yay -S omasium-bin`.

### Debian, Ubuntu and Fedora

Choose the v0.5.1 package for your distribution.

```sh
# Debian / Ubuntu
file="omasium-0.5.1-linux-$(uname -m).deb"
gh release download v0.5.1 -R bowerbird-si/omasium -p "$file" &&
  gh attestation verify "$file" -R bowerbird-si/omasium &&
  sudo apt install "./$file"
```

```sh
# Fedora / Nobara
file="omasium-0.5.1-linux-$(uname -m).rpm"
gh release download v0.5.1 -R bowerbird-si/omasium -p "$file" &&
  gh attestation verify "$file" -R bowerbird-si/omasium &&
  sudo dnf install "./$file"
```

On Bazzite, use `rpm-ostree install "./$file"` for the verified RPM and reboot into the new deployment.

### Nix

With flakes enabled, run the pinned release directly or add the default package to Home Manager.

```sh
nix run github:bowerbird-si/omasium
```

### Portable archive

Use GitHub CLI and GNU tar with zstd support. Verify the checksum list and the matching archive before extracting.

```sh
version=0.5.1
bundle="omasium-$version-linux-$(uname -m)"
gh release download "v$version" -R bowerbird-si/omasium -p "$bundle.tar.zst" -p SHA256SUMS.txt &&
  gh attestation verify SHA256SUMS.txt -R bowerbird-si/omasium &&
  awk -v file="$bundle.tar.zst" '$2 == file' SHA256SUMS.txt | sha256sum -c - &&
  gh attestation verify "$bundle.tar.zst" -R bowerbird-si/omasium &&
  tar --zstd -xf "$bundle.tar.zst"
```

Run `"./$bundle/bin/omasium"` directly or use `"./$bundle/scripts/install-user"` to install **Omasium (local)** under `~/.local`. This gives you `omasium-local`, `omasium-ctl-local` and `omasium-mcp-local`, keeping system commands and default URL handlers intact. Use `--engine magnetite --attest` on first install for H.264 and AAC. Read the [profile precautions and media requirements](docs/media-playback-plan.md#using-the-optional-media-engine) before switching. For each update, verify and extract the new archive and run its installer again. It remembers your choice and switches the local launchers together after verification. Save your work and quit all Omasium windows before launching the new version.

### Build from source

**Arch / Omarchy**

```sh
sudo pacman -S --needed pkgconf libxkbcommon wayland fontconfig freetype2 \
  vulkan-icd-loader alsa-lib dbus cmake clang
```

**Ubuntu 24.04**

```sh
sudo apt-get install -y --no-install-recommends pkg-config libxkbcommon-dev \
  libwayland-dev libfontconfig1-dev libfreetype-dev libvulkan-dev \
  libasound2-dev libdbus-1-dev cmake clang
```

Install Rust with `rustup`; [rust-toolchain.toml](rust-toolchain.toml) pins 1.100.1 with `rustfmt` and `clippy`.

### Run the window

```sh
git clone https://github.com/bowerbird-si/omasium && cd omasium

# Builds omasium, omasium-cef, omasium-ctl and omasium-mcp.
cargo build --locked --features cef

target/debug/omasium                      # first run opens the bundled journal page
target/debug/omasium https://example.com  # or any http(s) address
```

The first `cef` build downloads the CEF runtime (a 416 MiB archive on ARM64) and needs several GiB of disk. `.cargo/config.toml` caches it under `target/cef`; point `CEF_PATH` at a shared directory to reuse one download across checkouts:

```sh
export CEF_PATH="$HOME/.cache/omasium/cef"
```

Rendering picks the DMA-BUF path automatically when the compositor and GPU support it. Force a mode with `--accelerated` or `--software` (or `OMASIUM_RENDER_MODE`). On a memory-constrained machine add `-j 1` to the build. A shell-only build (`cargo run --locked -p omasium`) skips the engine download and opens the native start page.

### Check the build

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo test --locked --workspace --features cef   # include the engine tests
```

The Rust tests run without a display.

### Check Chromium

```sh
target/debug/omasium --check-engine
```

Starts CEF with a disposable profile, verifies the Chromium subprocess and its loaded resources, then shuts down without opening a page. The helper loads its sibling `libcef.so` directly, so no system install is needed. The [verification record](docs/implementation.md#phase-02-verification) lists package revisions and checksums.

### Check frame production

```sh
target/debug/omasium --check-frames --output target/frame-diagnostics.json
target/debug/omasium --check-surface
```

`--check-frames` runs the embedded [frame fixture](fixtures/frames.html) offscreen in software and shared-texture sessions at 1×, 1.25× and 2×. `--check-surface` reports the GPU the shell and the engine can use. [Phase 2](docs/phase-2.md#21-make-frame-production-observable) explains how to read the results.

### Reproduce the smoke test

```sh
CARGO_BUILD_JOBS=1 scripts/smoke --clean
```

Exports committed `HEAD` to a temporary directory, builds from an empty target and CEF cache, then checks formatting, Clippy, the Rust tests and a headless render. Reports land under `target/smoke/`. For interactive coverage, `scripts/live-smoke` drives real windows inside a private headless Sway session, and `scripts/a11y-smoke` checks the AT-SPI tree.

### Test text input

`scripts/input-smoke` starts its own Wayland display, session bus and Fcitx5 with Mozc in a temporary home, then exercises insertion, focus, palette navigation, Japanese conversion, clipboard and emoji deletion. See the [input verification record](docs/phase-2.md#26-keyboard-text-input-and-clipboard).

## Compatibility & Support Boundaries

Omasium ships stock open-source CEF/Chromium 158 binaries on Linux Wayland (`x86_64` and `aarch64`). Know these platform boundaries upfront before switching daily workflows:

| Area | Current Support | Details |
| --- | --- | --- |
| Web video & audio | Open codecs (`VP8`, `VP9`, `AV1`, `Opus`, `Vorbis`) out of the box | Stock CEF omits proprietary `H.264` / `AAC` / `HEVC` codecs and Google Widevine CDM (`DRM` streaming). See [Compatibility matrix](docs/phase-3-compat-matrix.md). |
| Passkeys & WebAuthn | Chromium’s separate Passkeys & Security Keys window | Live dialog opening, cancellation and retry are covered. Physical phone and USB sign-in need verification. See [phone sign-in](docs/auth-extensions.md#42-phone-and-security-key-sign-in). |
| Extensions (MV3) | Local unpacked & CRX3-verified extensions + native messaging host projection | Chrome Web Store sync and MV2 background pages are intentionally unsupported; extensions never load in Private workspaces. |
| Compositor & GPU | Zero-copy Vulkan DMA-BUF on Wayland (`wl_drm` / `zwp_linux_dmabuf_v1`) | Automatically falls back to 60 Hz software rendering when DMA-BUF import is unavailable (override with `--software` / `--accelerated`). |

## Automation

**Approve session** lets a local CLI or MCP client reconnect until the browser exits. **Always allow** remembers the same client build, path, name and profile. Use **Ctrl+K** and type `>Disconnect all external sessions` to revoke access. [Review the scope and CLI example](docs/implementation-status.md#let-a-local-agent-keep-working).

External control goes through one action catalog, and the catalog is the only way in. Only `call` needs a running browser; the rest work offline.

```sh
omasium-ctl commands --domain tab        # list actions
omasium-ctl describe page.snapshot       # parameters, authority, examples
omasium-ctl call page.snapshot --focused --json
omasium-ctl run workflow.lua             # sandboxed Lua 5.4 browser workflow
omasium-ctl sync status                  # inspect HLC CRDT sync state
omasium-ctl route test https://github.com/omacom/omarchy
omasium-ctl extract page.html --mode article --base-url https://example.com
omasium-ctl config check                 # validate config.lua without applying it
omasium-ctl setup vault                  # read-only password-manager diagnostics
omasium-ctl auth passkey-check           # hidraw, BlueZ and extension conflicts
```

- **Transport.** A Unix socket at `$XDG_RUNTIME_DIR/omasium/broker.sock` (override with `OMASIUM_SOCKET`), created `0600` and checked with `SO_PEERCRED`.
- **Authority.** The shell mints a per-session owner token (`0600` sibling `.token` file + `OMASIUM_SESSION_TOKEN` inside the Agent tab). External clients without it connect with scoped access and cannot self-approve grants or bypass Private Hand-off.
- **MCP.** `omasium-mcp` derives its tools 1:1 from the same catalog and adds no authority of its own. `omasium-mcp --print-tools` prints the schema without a running browser.
- **Boundaries.** Owner notes, vault, passkey prompts, Private Hand-off, and Private sessions are never exposed to external callers.

```json
{ "mcpServers": { "omasium": { "command": "omasium-mcp" } } }
```

The [CLI design](docs/cli.md) covers the full command catalog, supervision surfaces, and Lua 5.4 workflow runtime.

## Security

These are treated as invariants. A bypass of any of them is a vulnerability, not a bug.

| Boundary | Guarantee |
| --- | --- |
| Renderer sandbox | `omasium-cef` keeps the Chromium sandbox on and separates human profiles from Private sessions and automation workers. |
| Private sessions | Tabs, downloads, form input and history never reach SQLite, sync logs, launcher indexes or desktop recents. |
| Owner-only surfaces | Notes, vault, passkey prompts and Private Steps are isolated from CLI and MCP callers and from web content. |
| Local broker | `0600` socket, `SO_PEERCRED` same-UID check, explicitly scoped grants for external clients. |
| Lua sandboxes | No `os`, `io`, `package`, `debug`, `load` or bytecode; memory and instruction budgets; `require` limited to the config directory. |
| Extensions and passkeys | CRX3 signatures verified before unpacking; `rpId` and secure-context checks enforced in the browser process. |

Dependencies are policed by [`deny.toml`](deny.toml) (advisories, licenses, sources) and Dependabot, and builds run with `--locked` against the committed `Cargo.lock`.

Found something? Please do not open a public issue. Use [private vulnerability reporting](https://github.com/bowerbird-si/omasium/security/advisories/new) and read [SECURITY.md](SECURITY.md) for scope and response targets.

## Documentation

| Topic | Read |
| --- | --- |
| Product and architecture | [Plan](docs/plan.md) · [Decisions](docs/decisions.md) · [Feature tree](docs/features.md) |
| Roadmap and verification | [Implementation phases](docs/implementation.md) · [Phase 2: Wayland rendering and input](docs/phase-2.md) · [Compatibility matrix](docs/phase-3-compat-matrix.md) |
| Shell surfaces | [Windows and splits](docs/windows.md) · [Tab organization](docs/organization.md) · [Right panel and notes](docs/right-panel.md) · [Reader](docs/reader.md) · [Lenses](docs/lenses.md) |
| Protection and sign-in | [Shield](docs/shield.md) · [Auth and extensions](docs/auth-extensions.md) |
| Platform | [Memory](docs/memory.md) · [Sync](docs/sync.md) · [Downloads and media](docs/downloads-media.md) · [Routing and Peek](docs/routing-peek.md) |
| Control | [CLI](docs/cli.md) · [Lua configuration](docs/configuration.md) |
| Design | [Offline mockups](mockups/index.html) (open locally; no build or server) |

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) before you start: it covers the toolchain, the CEF cache, and the rule that any change to the chrome ships with live Wayland screenshots. The [Code of Conduct](CODE_OF_CONDUCT.md) applies everywhere in the project.

Questions, help and ideas: join the Bowerbird community on [Discord](https://bowerbird.si/community).

## License

Omasium is open-source software licensed under the [MIT License](LICENSE). Third-party Chromium/CEF notices ship alongside release bundles in `CHROMIUM_CREDITS.html`. The shell's built-in fonts, Inter and IBM Plex Mono, are under the [SIL Open Font License](packaging/licenses).

<br />

<div align="center">

<a href="https://www.star-history.com/#bowerbird-si/omasium&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=bowerbird-si/omasium&type=Date&theme=dark" />
    <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/svg?repos=bowerbird-si/omasium&type=Date" />
    <img alt="Star History Chart" src="https://api.star-history.com/svg?repos=bowerbird-si/omasium&type=Date" />
  </picture>
</a>

</div>
