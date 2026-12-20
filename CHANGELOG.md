# Omasium changelog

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
