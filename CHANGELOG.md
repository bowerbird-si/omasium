# Omasium changelog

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
