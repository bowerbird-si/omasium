# Omasium changelog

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
