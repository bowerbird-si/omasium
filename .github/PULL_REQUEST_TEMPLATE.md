## Summary

<!-- Briefly explain what this PR changes and why. -->

- Closes / Relates to:

## Visual Changes (Required for UI / Shell PRs)

<!-- If this PR changes any GPUI chrome, overlays, panels, Reader Mode, or theming,
     attach real Wayland screenshots. For visual changes to existing screens,
     include a Before | After comparison table. Delete this section if non-visual. -->

| View | Before | After |
| --- | --- | --- |
| _N/A (non-visual PR)_ | — | — |

## Security & Privacy Checklist

- [ ] No weakening of Chromium renderer sandbox, Private non-persistence, or human-owner-only surfaces (Notes, Vault, Passkeys, Private Steps)
- [ ] No untrusted renderer/web input trusted for origin/`rpId`/broker/Lua sandbox boundaries
- [ ] No new unreviewed dependencies (or `deny.toml` / license & advisory checks pass)

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --locked --workspace --all-targets -- -D warnings`
- [ ] `cargo test --locked --workspace`
- [ ] Tested on live Wayland / CEF (if engine or UI changed)
