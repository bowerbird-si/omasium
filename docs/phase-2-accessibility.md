# Phase 2.7 · Accessibility proof and recovery

Independent accessibility and recovery implementation for [Phase 2.7](phase-2.md#27-accessibility-and-recovery), stacked atop Phases 2.1–2.6 and harmonized with Phase 2.2’s measured page geometry, Phase 2.4’s accelerated GPU surface path, Phase 2.5’s browser overlays (`Ctrl+Shift+D` modal `"Page details"` dialog), and Phase 2.6’s `PageInput` focus controller.

## Architecture and module layout

The bulk of the accessibility logic lives in dedicated modules with small hook sites in the existing shell and helper files:

| Module | Responsibility |
| --- | --- |
| [accessibility.rs](../crates/omasium/src/accessibility.rs) | Pure-Rust protocol types, active `(document, tree_id, node_id)` identity (`A11yNodeKey`), multi-frame `A11yDocumentState`, relative-bounds resolution, measured `PageGeometry` scaling, deduplication, and stale-target validation. |
| [bin/omasium-cef/accessibility.rs](../crates/omasium/src/bin/omasium-cef/accessibility.rs) | Real `CefAccessibilityHandler` (`OnAccessibilityTreeChange`, `OnAccessibilityLocationChange`), helper-side document/node validation, and the in-process CDP reverse-action bridge (`Focus`, `Activate`, `ScrollIntoView`, `SetValue`). |
| [a11y_view.rs](../crates/omasium/src/a11y_view.rs) | GPUI `A11ySubtreeBuilder` projection beneath the measured `WebView` rectangle, per-frame `Window::on_a11y_action` registration, and `active_descendant` focus tracking (unified with Phase 2.5’s modal `"Page details"` `OverlayKind::Dialog` in [overlay.rs](../crates/omasium/src/overlay.rs)). |
| [tests/accessibility.rs](../crates/omasium/tests/accessibility.rs) | Headless unit/integration tests covering simulated device-loss recovery, live CEF tree/bounds/location updates, offscreen reverse form & CSP link interactions, unsupported/stale action rejection, renderer `SIGKILL` recovery, and helper disconnect recovery. |
| [scripts/a11y-smoke](../scripts/a11y-smoke) | Private headless Sway + isolated D-Bus/AT-SPI 2.0 end-to-end verification against the live GPUI `omasium` window (no user compositor, desktop bus, or network access). |

Hook sites in [lib.rs](../crates/omasium/src/lib.rs), [main.rs](../crates/omasium/src/main.rs), [web.rs](../crates/omasium/src/web.rs), [bin/omasium-cef.rs](../crates/omasium/src/bin/omasium-cef.rs), and [bin/omasium-cef/live.rs](../crates/omasium/src/bin/omasium-cef/live.rs) remain minimal so parallel Phase 2 work can integrate cleanly.

## Recorded upstream API gaps and bridge design

1. **Missing CEF reverse accessibility action API.** Pinned CEF `158.0.7` (`CefBrowserHost`) and `cef` `158.1.1` expose `SetAccessibilityState` and one-way `CefAccessibilityHandler` callbacks (`OnAccessibilityTreeChange`, `OnAccessibilityLocationChange`), but provide **no** `PerformAccessibilityAction` / `SendAccessibilityAction` (`ui::AXActionData`) method.
2. **Missing `domNodeId` in CEF tree payloads.** Live testing on CEF `158.0.7` confirmed that `OnAccessibilityTreeChange` omits `domNodeId` from node `attributes` (and serializes states under the singular `"state"` dictionary). To avoid fabricating pointer clicks at assumed coordinates, the helper resolves `(document, tree_id, node_id)` via in-process Chromium DevTools Protocol (`CefBrowserHost::SendDevToolsMessage` + `DevToolsMessageObserver`, no open debugging port):
   - `Accessibility.getFullAXTree` maps Chromium's `AXNodeId` to `backendDOMNodeId`.
   - `DOM.focus` and `DOM.scrollIntoViewIfNeeded` act directly on `backendNodeId`.
   - `DOM.resolveNode` + `Runtime.callFunctionOn` (with `userGesture: true` and `Runtime.releaseObject` cleanup) handles `Activate` and `SetValue` on real connected DOM elements, including offscreen controls and strict-CSP pages without `script-src` (`omasium://journal/`).
   - Every async CDP reply re-validates the active `document` and live `A11yDocumentState` before mutating DOM state.
3. **AT-SPI `EditableText` gap in `accesskit_atspi_common 0.19.1`.** `accesskit_atspi_common` maps `Action::SetValue` only to numeric `org.a11y.atspi.Value.set_current_value` and does not implement `org.a11y.atspi.EditableText`. String `SetValue` is supported at the GPUI AccessKit / CEF bridge layer; over Linux AT-SPI, focusing an editable control via `Component.grab_focus()` (`Action::Focus`) followed by keyboard input works end to end.
4. **AccessKit `Role::Label` text convention.** `accesskit_consumer` derives AT-SPI names for `Role::Label` from `node.value()` (`label_comes_from_value() == true`), not `node.label()`. Static text nodes (`StaticText`, `LabelText`) therefore populate `value` so AT-SPI clients observe live page text and `<output aria-live="polite">` updates.
5. **Wayland window focus in `gpui_platform_linux 0.3.0`.** `gpui_platform_linux` updates `accesskit_unix::Adapter::update_window_focus_state` on `wl_keyboard::Event::{Enter, Leave}` rather than `xdg_toplevel::State::Activated`. In a headless compositor without a persistent keyboard attached to `seat0`, transient `wtype` calls leave the adapter unfocused upon exit; `scripts/a11y-smoke` keeps a session-scoped virtual keyboard attached inside its private Sway session so `Atspi.StateType.FOCUSED` is verified live.

## Explicitly unsupported operations

The bridge rejects unsupported operations explicitly with `A11yActionStatus::Unsupported(...)` rather than guessing or silently succeeding:

- `SetValue` targeting non-editable, read-only, or disabled controls.
- Any reverse action targeting disabled, ignored, detached, or virtual (non-DOM) accessibility nodes.
- Cross-frame (`<iframe>`) reverse CDP resolution when CEF omits `domNodeId` on a subframe node.
- Actions not advertised in `A11yActionKind`: `Increment`, `Decrement`, `SetTextSelection`, `Expand`, `Collapse`, and custom actions.

## Unverified / deferred items

- **Orca screen reader (`untested`):** `orca` is not installed in the verification environment. Live AT-SPI 2.0 tree exposure, bounds, focus, dialog capture/dismissal, offscreen form activation, scale updates, document invalidation, and crash/disconnect recovery were verified via `gi.repository.Atspi` in an isolated session, which does not substitute for a manual Orca acceptance pass.
- **Real GPU device loss (`untested` on physical hardware):** `omasium --accelerated` with `OMASIUM_FORCE_A11Y=1` was verified end-to-end in private headless Sway (doc 1 GPU frame, `Ctrl+Shift+D` dialog open/dismiss, navigation to `omasium://draft/`, resize pool rebuild, clean exit with `cpu_upload_bytes=0` and zero software frames), and shared accessibility state clearing/recovery is covered via simulated device loss in `tests/accessibility.rs` and `tests/gpu_accelerated_live.rs`; physical `VK_ERROR_DEVICE_LOST` remains unverified.
- **Physical monitor removal and system suspend/resume (`untested`):** Live Wayland Fcitx5/Mozc (`scripts/input-smoke`, 12/12) and live AT-SPI 2.0 (`scripts/a11y-smoke`, 8/8) both pass on the integrated stack; physical display unplug and system suspend/resume remain unverified.
