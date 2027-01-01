# Omasium changelog

## v0.5.3 (2027-01-02)

- Update the optional Linux media engine to [Magnetite 160.1.0-11](https://github.com/magnetite-browser/magnetite-cef/releases/tag/160.1.0-11) with Chromium 160.0.8195.91. Stock downloads still use CEF 158.0.7.

## v0.5.2 (2026-12-30)

- Update the optional Linux media engine to [Magnetite 160.1.0-9](https://github.com/magnetite-browser/magnetite-cef/releases/tag/160.1.0-9) with Chromium 160.0.8195.86. Stock downloads still use CEF 158.0.7.
- Report the newest stable CEF build for each Linux architecture even when the upstream index lists an older branch first.

## v0.5.1 (2026-12-28)

- Add a separate, explicit **"Organize tabs and folders"** approval scope for local external CLI/MCP clients via `supervision.request_grant` (`{"scope":"organize"}`). Existing browsing approvals (`Approve session` / `Always allow`) never silently gain folder-organization actions, and organize approvals never gain page content access, cookies, notes, vault, Private windows, or `folder.delete`. Grants remain bound to verified peer executable + SHA-256 + client ID + profile, strip cleanly on profile backup restore, and revoke via **Disconnect** / **Disconnect all**.
- Wire live external & owner organization commands in the browser shell: `organization.snapshot`, `folder.create`, `folder.rename`, `folder.move`, `folder.reorder`, `folder.toggle`, `tab.move` into/out of folders (preserving live `ViewId` without reloading), `tab.reorder`, atomic `organization.apply` (supporting zero-mutation `--dry-run` preview and intra-batch folder `ref`s), and own-batch-only `organization.undo`.
- Enrich `tab.list` and `organization.snapshot` with `workspace_name`, `folder_id`, and `pin_id` alongside `workspace_id` (`null` for the default `Main` workspace window, `ws_<ULID>` for named workspaces) while keeping Private windows and tabs strictly excluded from external callers.
- Add background agent tab control without stealing focus, hidden-space click fallback, iframe/OOPIF automation support, a visual tab-rail indicator for agent-controlled tabs, and explicit foreground window raise on human handoff.
- Stop Hyprland OS cursor warping and window focus stealing during background automation, fix HTML5 KVM `<video>`/`<canvas>` keyboard scancodes, and persist 24-hour agent session approvals across restarts.
- Update dependencies: `adblock` 0.14.0, `accesskit` 0.25.2 (avoids disclosing password input contents), `libc`, `rustix`, `notify`, and `thiserror`.

## v0.5.0 (2026-12-26)

- Draw the window and controls with [Rune](docs/rune.md) instead of GPUI. Pages sit on rounded cards in one quiet surface, the highlight behind the chosen tab, search result or setting slides to the next one, and settings have real switches. Tabs, shortcuts, commands and profiles work as before.
- `omasium --check-surface` now reports the GPU found and no longer draws a test pattern. Open `omasium://surface-test` to see one.
- Stop reporting "Restored your windows after an interrupted session" after a normal exit.
- Remove the engine's temporary folder in `/tmp` on exit. Each run used to leave about 2 MB there.
- Tell screen readers whether switches and check boxes are on.
- Ask before a link opens another app, such as a mail or chat program.
- Ship the licences of the built-in Inter and IBM Plex Mono fonts.
- Known limits: the first start after an update takes longer than before, the shell binary is about 20 MB larger, and scrolling in power-saver mode uses more CPU because it is no longer held at 30 frames per second.

## v0.4.4 (2026-12-23)

- Add **Open link in background tab** as the second option in the link context menu so you can queue links without leaving the current page.
- Fix live theme styling on VRT NWS (`vrt.be/vrtnws`) across dark and light Omarchy themes by remapping its HSL palette tokens cleanly, preserving dark scrim text and button contrast, and recognizing regional/section routes.
- Upgrade Linux zero-copy DMA-BUF presentation to support multi-plane (`1..=4`) modifiers (Intel CCS and AMD DCC, both shared-fd and disjoint allocations), explicit `VK_QUEUE_FAMILY_FOREIGN_EXT`/`EXTERNAL` ownership barriers, and `sync_file` acquire fences.
- Add zero-link Linux GPU backend probing via `dlopen("libvulkan.so.1")` before CEF initializes, rejecting software/virtual Vulkan ICDs (`llvmpipe`, `lavapipe`, `swiftshader`, `softpipe`, `dozen`) and safely falling back under WSL or `LIBGL_ALWAYS_SOFTWARE=1` (overridable via `OMASIUM_LINUX_GPU`, reported by `--check-surface`).
- Upgrade the embedded Agent terminal tab (`Ctrl+Alt+A`) to a full 2D VT100/xterm/DEC/Kitty terminal emulator with alternate screen (`1049`), `DECSTBM` scroll regions, synchronized output (`2026`), wide/combining grapheme cells (`2027`), bracketed paste (`2004`), focus events (`1004`), SGR mouse (`1006`), in-band resize (`2048`), OSC 0/2/8/52, 256/TrueColor SGR, Kitty keyboard encoding, scrollback viewport, copy (`Ctrl+Shift+C`), bracketed paste (`Ctrl+Shift+V`), and in-terminal search (`Ctrl+Shift+F`).
- Add owner-only headless Chrome inspection via the `shell.ui_tree` CLI/MCP broker action (strictly hidden and denied to external clients) and `omasium --dump-chrome-tree[=<path>]` for deterministic GPUI chrome snapshots.

## v0.4.3 (2026-12-21)

- Fix sign-in popups that left Claude on a blank Google page. Each popup opens in a separate tab with its original Chromium context and can return a result to the site. Closing it returns focus to the opener.
- Keep temporary popups out of session restore, browsing history and recently closed tabs. If a Google page is already stuck, restart Omasium and try **Continue with Google** from Claude again.

## v0.4.2 (2026-12-21)

- Keep site icons on restored and sleeping tabs. Omasium remembers ordinary icons by profile and origin after the first visit on this build. Restoring an icon works offline. Private icons stay in memory.
- Use **Ctrl+K** and type `>Quit and keep all windows` before restarting. **Recover Windows** in the desktop launcher lets you select windows after a crash. **Safe Mode** opens a temporary profile with extensions and agent access disabled.
- Get a local **Update ready** notice when the installed executable changes. Omasium saves a [profile backup](https://github.com/bowerbird-si/omasium/blob/v0.4.2/docs/implementation-status.md#updates-and-profile-rollback) before opening an existing profile with a new build. Allow extra time and disk space on the first launch.
- Use **Ctrl+Shift+D** to clear cookies, persistent storage or web-app Cache Storage for the current site. Review the impact and confirm each action separately.
- Drag an ordinary tab onto another window's target in the rail. Use `>Undo tab move` to return it. Restoring multiple splits now keeps the selected pair, pane focus, orientation and divider position.
- Review agent names, permissions and pause state. CLI and MCP clients can wait for approval or handoff with `supervision.status` and `wait_ms`. The browser never repeats the interrupted action.
- Update the optional media engine to [Magnetite 160.1.0-3](https://github.com/magnetite-browser/magnetite-cef/releases/tag/160.1.0-3) with Chromium 160.0.8195.80. This third-party build runs all tabs when selected. The standard downloads still use stock CEF 158. Arch and managed portable upgrades retain the engine choice.

## v0.4.1 (2026-12-21)

- Keep your media engine on upgrades with the Arch recipe or the new portable `scripts/install-user` installer. New installations default to stock CEF 158. For H.264 and AAC select [Magnetite CEF 160](https://github.com/bowerbird-si/omasium/blob/v0.4.1/docs/media-playback-plan.md#using-the-optional-media-engine). The third-party engine runs all tabs and can migrate profile data. Back up your closed profile before switching.
- Check for stable releases with **Ctrl+K → >Check for updates** or `omasium --check-updates`. The check runs on request and does not install software.
- Move and reattach live tabs, manage splits and reorder tabs from the CLI and MCP. Source window and document checks prevent stale moves. Reload and history commands act on the specified tab.
- Verify H.264 video frames and AAC samples through fullscreen and picture-in-picture. Three public X posts played and resumed after tab switches on ARM64 with the optional engine.
- Exercise native WebAuthn sign-in and registration prompts, cancellation, retry and broker suspension. [Physical iPhone sign-in and signed-in X playback](https://github.com/bowerbird-si/omasium/blob/v0.4.1/docs/implementation-status.md#hands-on-checks-still-needed) still need hands-on verification.

## v0.4.0 (2026-12-20)

- Enable native H.264 and AAC with the optional [Magnetite CEF 160 build](https://github.com/magnetite-browser/magnetite-cef/releases/tag/160.1.0). Three public X posts that failed in v0.3.0 played in this build on ARM64. The standard downloads still use stock CEF 158.
- On Arch, use `OMASIUM_MEDIA_ENGINE=magnetite makepkg -si` with the verified recipe in a clean directory. The downloaded third-party engine runs every tab and can upgrade your Chromium profile. Back up your closed profile before switching. [Portable instructions and verification](https://github.com/bowerbird-si/omasium/blob/v0.4.0/docs/media-playback-plan.md#using-the-optional-media-engine).
- Check Bluetooth power with **Ctrl+K → >Check phone passkeys**. Slow requests show guidance if Bluetooth is unavailable. Use the QR code in Chromium’s sign-in window. Completing a phone sign-in still needs physical verification.
- Install the two ATK libraries required by Chromium on minimal Fedora systems. Build both Linux architectures against glibc 2.39 for Ubuntu 24.04 and Debian 13 compatibility.
- Test decoded frames and unmute during floating-video transfers, verify both engines on Linux, and check upgrades from v0.3.0.

## v0.3.0 (2026-12-19)

- Restore multiple windows together after an interruption. Use `--list-recovery`, `--recover-session` or `--fresh-session` to choose which windows to reopen.
- Choose **Always allow** for a trusted local CLI or MCP client in the current profile. Review or revoke access from the command palette. `supervision.status` shows pending and granted access across calls.
- Improve focus after approval, use Chromium input for clicks, typing and keyboard actions, and add scoped, paginated snapshots with multi-select state.
- Use Chromium's own passkey and security-key dialog. Cancellation and retry were tested locally. Completing a phone sign-in still needs physical verification.
- Add bookmark import with undo, site data review, profile-bound app windows and a launcher picker. Preserve library edits during folder sync and keep the live video player when floating a tab.
- Show media diagnostics and an explicit handoff to an installed browser in Page details. The stock engine still lacks H.264 and AAC. Affected X videos may fail to play in Omasium.

## v0.2.0 (2026-12-19)

- Add Debian and RPM packages for x86_64 and aarch64, AppStream metadata and a Nix flake.
- Correct Arch prerelease ordering and add optional stable AUR publishing.
- Extend checksums and build provenance to native packages.

## v0.2.0-alpha.1

- Transfer live tabs between windows without reloading and drag tabs out on Wayland.
- Coordinate tab suspension with page acknowledgements and unload handlers.
- Share the broker and live content blocking across windows. Move vault work off the UI thread.
- Persist sync identities and sequence numbers, and expand CLI and MCP integration tests.

## v0.1.0-alpha.1

- Ship the native Wayland shell, Chromium engine, CLI and MCP server for both Linux architectures.
- Publish compressed bundles, a checksummed Arch recipe, manifests, SPDX reports and build attestations.
