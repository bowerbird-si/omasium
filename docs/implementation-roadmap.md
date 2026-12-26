# Omasium implementation roadmap after v0.2.0

[Current implementation, verification and remaining work](implementation-status.md)

19 December 2026 · Reviewed `d611a5c` · [Media implementation plan](media-playback-plan.md) · [Original phases and test records](implementation.md) · [Product design](plan.md)

**Goal.** A user can install Omasium, bring over their working set, browse for a week, play videos, sign in, take a call, move tabs between windows, recover from an interruption and upgrade without losing work. The release numbers below are proposed milestones. Each task describes the intended implementation. The evidence table describes the reviewed build.

[Evidence](#what-was-observed) · [Reliability](#021-reliability) · [X and media](media-playback-plan.md) · [Daily use](#03-daily-use) · [Desktop workflows](#04-desktop-and-development-workflows) · [Packaging](#packaging-and-release-work) · [Verification](#verification-commands) · [Rollback](#release-evidence-and-rollback)

## Delivery order

| Milestone | Start here | Exit condition |
| --- | --- | --- |
| 0.2.1 reliability | R1 tests, R2 input and accessibility, R3 session ownership, M1–M2 media investigation and P1 package testing can start independently | R1–R7 pass, M1–M2 report accurate results, P1–P2 validate the release routes actually offered. Expedite a recovery fix if the larger changes take longer. |
| First compatible media build | Start M3 feasibility immediately. Run M4 against the selected installed runtime | Only claim X support for targets that pass the [live playback gate](media-playback-plan.md#m4-sign-off-on-playback). Ship the fix as soon as it qualifies. |
| 0.3 daily use | D1–D8 after their listed prerequisites, P3–P4 alongside them | Run the seven-day trial, publish the results for each platform and finish the rollback rehearsal. Keep failed workflows explicitly open. |
| 0.4 desktop and development workflows | E1 web apps and E2 projects first. E3–E7 can follow independently | Each feature passes its own acceptance test and can be disabled or removed independently. |

Use the IDs below as work packages. Split each into a reproduction test, a focused implementation and a packaged acceptance run where applicable. Record who implemented and verified each change. The [release checklist](#release-evidence-and-rollback) defines how to record results.

### First changes to land

1. Repair the CEF harness and add a required compile check for every CEF test target. This keeps the remaining fixes testable.
2. Land a store regression for the four-tab case with the smallest safe change to prevent cross-window deletions. Retain the full restart scenario as the acceptance test for R3. A narrow write fix alone cannot restore multiple GPUI windows.
3. Land the keymap event-order regression and fix independently. Run the existing input suite before and after the patch.
4. Add the packaged media fixture, normalized error reporting and exact engine identification. Start a compatible engine build separately so its lead time does not delay a session-recovery patch.
5. Finish application-owned session writes and restoration. Reuse that ownership model for sync and broker targeting. Migrate one command family and its tests at a time to the common dispatcher.

Keep the first four changes independently reviewable. If a smaller hotfix ships, name the remaining work explicitly and leave the larger milestone open.

## What was observed

| Area | Evidence from this review | Work |
| --- | --- | --- |
| Recovery | Four open tabs across two windows restored as two tabs in one window after a forced exit. The saved rows changed with the last window to write. | R3–R4 |
| Startup | A cold URL launch and a secondary window omitted new tabs from the saved session. A validated `restore_tabs = false` still reopened the previous draft. | R3–R4 |
| Build and CI | Formatting, Clippy, Arch metadata and 442 default tests passed. The browser built with CEF. A selected CEF run passed 227 tests including overlap. The full CEF suite failed at an outdated `CreateView` initializer. | R1 |
| Wayland | A persistent virtual keyboard reproduced a startup panic twice. The IME suite passed. Live smoke passed all three scenarios after changing only the stale geometry expectation in memory. | R1–R2 |
| Accessibility | The AT-SPI dump contained the page heading, form, link and submit action. The expected browser-owned Page details button was absent. The point at which the chrome disappears remains to be determined. | R2 |
| Configuration | A validated shortcut did nothing. A custom command appeared in the palette but selecting it produced the CLI catalog toast. Source inspection found no runtime application of two visible history and download preferences. | R5–R6 |
| Video | Installed ARM64 package rejected independent H.264 and AAC samples. VP9/Opus and AV1 played. The user reports all X videos fail. A live X trace is outstanding. | M1–M4 |
| Other integration gaps | Code inspection found partial sync mutation coverage, per-window broker listings, placeholder behavior for some commands, and URL-based Peek promotion and PiP. Verify each with a failing end-to-end test before changing it. | R7, D3–D6 |

## 0.2.1 reliability

### R1. Restore the release checks

**Owners** · engine and CI. Start immediately.

- Fix the [CEF test harness](../crates/omasium/tests/shield_downloads_media.rs) to pass `is_private` and `profile_storage_key` at view creation. Use a typed fixture builder shared by the test cases. Ordinary Main starts with `false` and `None`. Create Private and named-profile views with their intended options from the first navigation. Keep separate coverage of later state changes.
- In [CI](../.github/workflows/ci.yml), keep the default checks on both architectures. Add CEF all-target Clippy and compilation of every test target, run the full CEF suite in a prepared Linux environment and run the live scripts on suitable Wayland runners. Cache by architecture, lockfile and engine identity. Report any hardware-only test skipped by a hosted runner as pending hardware verification.
- Replace [live-smoke](../scripts/live-smoke)'s fixed page size with an assertion against independently measured content bounds, scale and the new layout revision. In the observed 780×520 logical window, a 232 px rail and 30 px top bar left 548×490, or 1096×980 at 2×. Assert that the page resizes, paints and receives input at the new coordinates. Include folded rail, open panel and fractional scale. Wait for state changes instead of fixed delays.
- Capture test name, build manifest, compositor information, logs, a screenshot on failure and the last observed state in an isolated profile. Retain the renderer recovery and process cleanup assertions. Add a test that intentionally freezes layout updates to prove the new resize assertion fails.

**Pass when** a missing protocol field, stale frame, failed renderer recovery or broken packaged helper each fails a required job. A clean checkout passes the commands under [verification](#verification-commands).

### R2. Fix keyboard startup and accessible chrome

**Owners** · GPUI platform patch and shell. Use R1's new runner.

1. Reproduce in private Sway with a virtual keyboard that stays attached across browser restarts. In the [vendored Wayland client](https://github.com/bowerbird-si/omasium/blob/v0.4.4/patches/gpui_platform_linux/src/linux/wayland/client.rs), handle modifier and key events arriving before a usable keymap. Keep the latest modifier mask until a map arrives, ignore unmappable key events, clear repeat and compose state on removal, and update the companion [patch](https://github.com/bowerbird-si/omasium/blob/v0.4.4/patches/gpui_platform_linux-0.3.0.patch). Avoid replaying an old keystroke into a new window.
2. Run 50 launch and close cycles with and without a keyboard, then hotplug, change layout, hold Ctrl across focus changes and perform Japanese composition. Require zero panics, stuck modifiers or duplicated input. Repeat the IME tests at 1×, 1.25× and 2×.
3. Diagnose [a11y-smoke](../scripts/a11y-smoke) by checking the chrome root and CEF subtree separately. Inspect [topbar.rs](../crates/omasium/src/shell/topbar.rs), [a11y_view.rs](../crates/omasium/src/a11y_view.rs) and the GPUI root across compact and full widths. Keep the existing Page details role and action reachable. Distinguish a missing node from an outdated locator in failure output.
4. Verify F6 and reverse traversal, page-details open and close, modal focus return, offscreen fields, document replacement, renderer exit and scale-aware bounds. Include a manual Orca run and real Wayland before/after screenshots for chrome changes.

**Pass when** the unmodified final smoke scripts find and activate browser and page controls, with no dropped assertions or substituted mouse clicks.

### R3. Give the application one authoritative session

**Owners** · core, shell and store. This is the first data-loss fix. It unblocks R4, R7, D3 and D4.

**Reproduction.** In an empty profile open Journal and Draft. Detach Draft, open Geometry there, then open Controls in the original window. Observe both windows and query live rows in a disposable database. Kill only the test process group after a confirmed save. On restart expect two windows with two tabs each in their original order. Repeat with the write order reversed.

- Move ordinary session ownership out of each [window controller](../crates/omasium/src/shell/cef_engine.rs). Introduce an application-level session service around one `omasium_core::BrowserState`, one stable window registry, one sync manager per local device and one serialized store writer per database. GPUI windows hold a window ID, focus, overlays and view presentation state. Retain the [host router](../crates/omasium/src/host_router.rs) for CEF view ownership. Map GPUI window handles to core IDs explicitly.
- As the first safe patch, prevent a partial window snapshot from calling the store's [global missing-row deletion](../crates/omasium-store/src/store.rs). Accept only a complete validated checkpoint for global reconciliation. For incremental saves, scope upserts to the changed records and require explicit removal operations. Never infer deletion of a shared pin, profile, folder or workspace from absence in one window. Test this before enabling secondary-window writes.
- Make detach, attach, reorder, split and window close explicit core transitions. Reserve the destination, prepare the live view transfer, switch routing and commit source and destination together. Keep the original arrangement on failed adoption. Retain tab, profile, document, scroll and view identity. Process a closure only after the unload decision. Treat application shutdown differently from intentionally closing one of several windows.
- Route cold URL launches, multi-URL desktop opens and later processes through one application owner. Preserve route decisions and profile assignment. Separate applying an old session from recording the current session. New ordinary windows participate even when they skip initial restore. A second process must never become a concurrent snapshot writer.
- On startup reconstruct every ordinary window and its ordered tabs, workspace, profile, selected pane, split ratio, pins, focus and rail state. Create live views only for visible panes. Handle missing monitors and invalid selected IDs. Exclude ephemeral windows, temporary authorizations and transient engine handles from storage.
- Use the existing schema where possible. If extra metadata is required, append a transactionally tested migration after [schema v3](../crates/omasium-store/src/migrations.rs). Keep a consistent pre-upgrade backup. Preserve ambiguous old rows for explicit recovery and avoid resurrecting every intentionally closed tab.

**Pass when** the four-tab reproduction, Ctrl+N, cold and warm external links, last-window exit, mixed profiles, canceled transfer, deliberate close, crash during adoption and a simultaneous Private window all yield the expected exact IDs and counts. Check the live UI, SQLite and restored UI.

### R4. Background saves and crash recovery

**Owners** · store and shell. Depends on R3's write contract.

- Assign each committed change a monotonic revision. Send immutable records to a bounded writer queue. Coalesce only replaceable UI changes such as scroll position and width. Preserve ordered structural changes, explicit deletion and sync operations. Acknowledge durable revisions on the UI thread. Prevent an old completion from replacing newer state.
- Flush structural changes promptly and drain on clean shutdown. Use a proposed 250 ms coalescing interval for presentation changes, with a one-second maximum under continuous input. Measure queue depth, commit latency and dropped frames. Keep SQLite and folder I/O off GPUI. Report write errors, offer retry and visibly mark temporary memory-only storage. Silence is unacceptable when reopening work depends on a save.
- Record clean shutdown and the last good revision. Offer restore all, selected windows or a fresh start after interruption. Cold-load a repeatedly crashing tab. After repeated startup crashes offer a temporary recovery mode with extensions disabled and software rendering. Keep the original snapshot until the user chooses or successfully restores.
- Apply `browsing.restore_tabs` on startup. Proposed semantics when off are to open a fresh ordinary session after clean exit, keep saved library data and offer explicit recovery after a crash. Never automatically reopen the previous tabs with the preference off. Test this separately from URL launch and window creation.

**Pass when** fake-time tests cover coalescing and ordering, injected disk-full and locked-database errors are visible, and interruption before and after a transaction yields a complete prior or next revision. Restarting with a corrupt latest checkpoint must leave the backup available.

### R5. Make keyboard, palette, Lua and client actions agree

**Owners** · config, protocol, broker and shell. Start alongside R3. Integrate with its registry before R7.

1. Inventory [config actions](../crates/omasium-config/src/actions.rs), [protocol specs](../crates/omasium-protocol/src/catalog.rs), shell bindings, palette entries, help, CLI and MCP tools. Assign a canonical ID, aliases, parameter schema, availability, allowed caller types, presentation and a real handler to each supported action. Preserve established aliases and intentionally local-only UI commands.
2. Normalize requests into a typed action, arguments, explicit target and caller context. Run validation, target resolution and existing authority checks before dispatch. Return a structured outcome after the actual transition. Local UI actions retain their own scope. Keep unimplemented actions out of executable discovery and return a clear unsupported result for compatibility callers.
3. Build the GPUI keymap from validated defaults and overrides. Replace the active layer atomically on reload, preserve the last good map on errors and avoid duplicate registrations. Respect site passthrough, editing contexts, IME and reserved chords. Resolve current conflicts such as Ctrl+Shift+I for DevTools versus attach, and Ctrl+Alt+D versus Ctrl+Shift+D for saving. Generate shortcut labels from the effective map.
4. Resolve `user.<name>` commands to their configured action and arguments, guard cycles and route through the same executor. Replace the generic [CLI catalog toast](../crates/omasium/src/main.rs) with the actual outcome. Verify `Ctrl+Shift+Y → window.new` and a custom review-queue command that opens a precise fixture URL from both key and palette.

**Pass when** equivalent allowed actions have identical effects through each supported entry point. Test remap, unbind, reload, conflicting bindings, stale targets and canceled prompts. A catalog test should fail whenever an advertised action has no implementation.

### R6. Make every preference observable

**Owners** · settings, store and helper. Coordinate with R4 and R5.

- Inventory every control in [settings.rs](../crates/omasium/src/shell/settings.rs) and each documented Lua key. Record default, source, validation, runtime consumer, hot-reload or restart behavior, persistence and a behavioral assertion. Include search, startup, appearance, reader, RAM, Shield, media, downloads, history, extensions, site rules and sync. Mark a pending feature unavailable until its consumer exists. Preserve Lua precedence and allow resetting individual UI overrides.
- Implement `history.days` with a controlled clock, indexed cutoff, bounded background batches at startup, daily and on preference changes. Zero keeps history indefinitely. Remove expired results from visited rows, FTS, caches, palette and launcher projections. Honor configured sync deletion semantics and preserve independently saved bookmarks, articles and notes. Preview the impact before shortening retention. Test the exact cutoff, restart, duplicate visits and interruption.
- Send `downloads.ask_where` through [host_protocol.rs](../crates/omasium/src/shell/host_protocol.rs). Replace the unconditional automatic [download continuation](../crates/omasium/src/bin/omasium-cef/downloads_media.rs) with an asynchronous SaveFile portal flow when enabled. Hold one pending request per download, validate the chosen path, handle collisions, cancel, window close, timeout and missing portal. Continue or cancel exactly once on the correct CEF thread. Preserve ordinary automatic downloads when disabled.
- Verify that preference changes affect all open windows and newly created views. Test concurrent downloads, private behavior, pause, resume, progress, origin metadata, cancellation and removal of partial files.

**Pass when** every enabled control changes the documented outcome in a live window and survives restart according to its scope. The tests must inspect the effect in addition to the serialized preference.

### R7. Make multi-window CLI and MCP results truthful

**Owners** · broker, CLI and MCP. Depends on R3 and R5.

- Enumerate the complete allowed window set from the application registry. Resolve explicit window and tab targets before any focused-window fallback. Address Peek and PiP by their own IDs. Return stale-target or ambiguous-target errors when appropriate.
- Return created IDs, focus and resulting layout only after successful creation or adoption. Reject detaching a lone tab when the UI disallows it. Make `pip.toggle` toggle, and ensure close and promote report success only after the target changes. Test closure during dispatch.
- Generate CLI examples and MCP schemas from supported catalog entries. Mark each command's connection requirement, including offline status behavior, live sync and workflows. Exercise the real packaged clients against a running two-window shell with a controlled fixture and the existing permission model.

**Pass when** the UI, CLI and MCP agree on IDs, scope and results before and after moving a tab and closing the first window. Unsupported actions never report success.

## 0.3 daily use

### D1. First run, migration and the default browser

**Depends on R3, R5 and R6.** Replace the first-run journal fixture with a useful start page and a skippable setup flow. Keep the fixture explicitly launchable for tests and demos.

- Give [bookmark import and export](../crates/omasium/src/shell_reader.rs) OpenFile and SaveFile dialogs. Keep the existing Netscape parser and the explicit-path CLI for scripts. Preview folders, duplicates, malformed entries and destination workspace. Support merge, cancel, progress and an undoable import batch.
- Add read-only adapters for Firefox, Chromium, Chrome and Vivaldi using consistent copies of explicitly selected profiles. Import exported HTML bookmark files from Arc and other browsers without a verified direct adapter. Start with bookmarks, then optional history and search engines. Show password-manager setup separately. Leave the source profile untouched.
- Offer opt-in HTTP and HTTPS default handling using XDG and the installed desktop entry. Verify both handler resolution and a real link open on Omarchy and a generic Wayland desktop. Preserve Omarchy's routing desktop entry. Record the previous choice for undo. Audit advertised file MIME types against actual file-opening support, adding a supported local-document flow or removing unhandled associations.

**Pass when** a new user can skip setup, import twice without duplicate data, export and re-import a nested library, cancel a large import, and undo the default change. Verify fresh, existing, locked and malformed source profiles.

### D2. Site controls and clearing data

**Depends on R6.** Connect the page-details badge and Settings to one profile-scoped site model. Reuse existing permission and zoom records, add browser-process queries for cookies, storage usage and exceptions, and clearly distinguish site, origin and profile.

- Show camera, microphone, location, notifications, clipboard, screen sharing, autoplay, zoom and Shield state as supported by the engine. Support reset and revocation. Show session-only decisions distinctly. Include active capture indicators and a stop action.
- Add site-specific and global clearing with category selection, verified counts, scope preview and explicit confirmation. Implement time ranges only for categories that can honor them. Explain sign-out and preserve files on disk when clearing download history. Wait for CEF completion before reporting success, invalidate all affected views and indexes and surface partial failures.
- Test two profiles on the same origin, sibling origins, active pages, restart, canceled clearing and removal from the palette and local search. Check that clearing one profile leaves the other unchanged.

### D3. Finish folder sync and notes

**Depends on R3–R4.** Use one writer identity and sequence allocator per device. Keep sync off by default. Target the existing folder transport and bundle import/export first. List other transports separately until tested.

1. Audit creation, edits, moves, reorder, unpin, deletion, import and undo across bookmarks, folders, ordinary and global pins, workspaces, Reading List bodies, optional owner notes and supported Shield overrides. The current [bridge](../crates/omasium/src/shell/sync_bridge.rs) seeds missing keys. Existing keys also need subsequent operations.
2. Commit each local change and its pending sync operation atomically. Persist the sequence and retry unacknowledged writes idempotently after restart. Serialize local commits and incoming merges. Do not emit a second local edit when applying a remote operation. Move transport scans, bundle processing and index updates off the UI thread.
3. Materialize incoming changes into SQLite, FTS and the live application model together. Use staged file writes and a recovery journal for Markdown files. Explicitly enable notes per user choice. Preserve both versions on competing offline edits, surface conflict copies and keep an unsaved editor buffer intact. Never infer deletion from a temporarily unavailable folder.
4. Add manual sync, optional folder watching with debounce and retry, last successful sync, queued changes, errors, pause, disconnect and a conflict resolver. Keep other devices' tabs in a separate read-only list if enabled. Keep active local windows and device-local project paths independent.

**Pass when** two disposable app homes sharing a folder converge after offline edits, deletion, rename, reorder, clock skew, repeated delivery and restart between commit and export. Verify both running UIs, Markdown, FTS and the next restart. Run the same suite with two windows per device and sync off. Retain the existing [sync tests](../crates/omasium-sync/tests/sync_suite.rs).

### D4. Live Peek, tab moves, splits and undo

**Depends on R3–R5.** Extend the existing live view transfer path to Peek promotion, opening beside, cross-window drag and reattachment. Replace [promotion by opening a URL](../crates/omasium/src/main.rs) with adoption of the current view where the owning context is compatible. Route standalone Peek requests through the app owner when available. Clearly label an unavoidable cross-process or different-profile reopen and require consent before discarding a draft.

- Keep back/forward history, active document, form input, scroll, selection and profile during live moves. On rejection restore the original view and focus. Respect unload prompts. Persist split axis, ratio, selected pane, rail order and workspace. Keep two panes as the design limit.
- Add clear drop targets, keyboard equivalents and a bounded undo history for moves, pin changes, folder actions, split changes and close/reopen. Apply batch operations atomically and invalidate stale undo records. Never promise recovery of unsaved page content after a renderer has been destroyed.
- Exercise the [window design](windows.md) and [Peek rules](routing-peek.md) on narrow and wide tiles, scaled displays, with a dirty fixture and a navigation counter. Require one page load during compatible promotion, zero lost draft characters, working undo, and exact restart layout.

### D5. Real picture-in-picture and conferencing

**Depends on M1–M2, R2, R3 and D2.** Decouple PiP work from codec availability by starting with the passing VP9 fixture.

- Prototype a live video surface through the existing CEF/GPUI compositor. Verify frame source, crop, scaling and lifecycle with one player. Evaluate host support for document PiP separately. If a separate video surface is unavailable, transfer the existing live view to a floating window with an explicit full-tab label and a return slot. Keep true video PiP marked incomplete until only the selected media is presented.
- Own a single PiP session per selected player with stable view and document IDs. Provide play, pause, mute, seek, return and close, handle replacement and navigation, and synchronize MPRIS and RAM protection. Restore original layout on return. Keep auto-PiP off by default and gate meeting or media modes on eligibility, user preference and cooldown.
- Exercise camera, microphone, device switching, meeting join, screen/window picker, PipeWire stream, cancellation, revocation, source closure, suspend and resume. Validate portal and file-upload dialogs interactively. Keep active calls, capture and PiP protected from routine freezing.

**Pass when** a playing clip enters and leaves PiP without a second navigation, duplicate audio or playback reset. Verify timeline continuity, one decoder session where supported, and correct close behavior. Complete a two-participant call and screen share on both targets. Report unsupported document PiP and hardware decode separately.

### D6. Reliable automation and developer tools

**Depends on R5–R7.** Extend [automation_bridge.rs](../crates/omasium/src/shell/automation_bridge.rs) and the typed helper protocol. Land event delivery before interception.

- Implement subscribe, unsubscribe, sequence, acknowledgement, cancellation, deadlines and bounded queues per document. Register before triggering navigation. Return an explicit overflow or invalidation result instead of losing lifecycle events. Stop delivery on document replacement, disconnect and revocation.
- In explicitly authorized disposable development contexts, implement the existing network routing interfaces for fixture responses, continuation and cancellation. Handle timeouts, teardown, redirects and pending requests deterministically. Keep live personal browsing outside this feature. Expose availability consistently across the shell, CLI, Lua and MCP.
- Compare the same visible fixture through the supported clients and a reference browser automation run. Include a rerendered form, ambiguous target, frame, popup, download, screenshot, PDF, interrupted wait and cancellation. Verify correct target and outcome with two simultaneous windows. Include a supervised test session, takeover and a synthetic hand-off.

**Pass when** no supported method falls through to a placeholder, pending work finishes or cancels exactly once, and tests verify both observed page state and client responses.

### D7. Omnibox and local recall

**Depends on R5, R6 and D2.** Keep Ctrl+L for addressing, Ctrl+K for local recall and Ctrl+T for a new destination. Use one resolver for typed URLs, localhost ports, explicit searches, configurable engine templates and bangs such as `!gh`, `!mdn` and `!arch`. Show the selected engine before sending a query. Support literal text and unknown bangs without surprises.

Rank exact open tabs, pins, bookmarks and recent visits using explainable local signals. Deduplicate equivalent destinations while keeping distinct profiles labeled. Cancel old queries as the user types. Keep online suggestions opt-in. Honor site shortcut passthrough and IME. Exercise malformed URLs, Unicode, duplicate hosts, cleared history, offline use and unsaved Ctrl+T dismissal. Benchmark p50 and p95 on a seeded 100,000-visit profile with a proposed 100 ms p95 local-results target.

### D8. Daily-driver qualification and maintainability

**Depends on the preceding daily workflows.** Run each daily workflow on packaged builds. Split modules as each owner changes them and require unchanged behavior tests before extracting a subsystem.

| Current code | Extraction boundary | Regression check |
| --- | --- | --- |
| [main.rs](../crates/omasium/src/main.rs) | Application lifetime, window registry, settings effects and action adapters | Multi-window restart and command equivalence |
| [cef_engine.rs](../crates/omasium/src/shell/cef_engine.rs) and [state.rs](../crates/omasium-core/src/state.rs) | Session service, navigation, organization and lifecycle transitions | Fake-clock tests and live transfer |
| [live.rs](../crates/omasium/src/bin/omasium-cef/live.rs) and [web.rs](../crates/omasium/src/web.rs) | View routing, input, surfaces, media and callback lifetime | GPU recovery, IME and player continuity |
| [panel.rs](../crates/omasium/src/shell/panel.rs) and [reader_view.rs](../crates/omasium/src/shell/reader_view.rs) | Panel sections, reader layout, selection and commands | Keyboard traversal, screenshot comparisons and reading position |

- Verify an actual password manager and its native messaging or supported vault route, extension install, popup, update, disable and removal. Exercise physical USB and phone passkeys, registration, login, cancellation, retry and account choice with dedicated test accounts. Report each vendor and path individually. Keep untested combinations labeled.
- Run GitHub review, docs, T3, X, YouTube, PDFs, printing, downloads, uploads, conferencing, shortcuts, extension and restore workflows. Include sleep/wake, monitor changes, GPU recovery, offline use and memory pressure.
- Use the [memory benchmark suite](memory.md) at 1, 20, 50 and 100 tabs. Record 20 cold and 20 warm starts, first usable frame, input latency, save time, idle CPU, PSS, GPU memory and dropped frames against v0.2.0 on matching hardware. Separate hardware and software results. Investigate any repeatable p95 regression above 10% as a proposed review threshold.
- Keep a seven-day issue log per target with task, package, severity, workaround, lost state and fallback-browser use. A full pass requires no lost committed work, startup crash, stuck call, unexpected restore or forced browser switch for the agreed supported journeys. Publish remaining limitations honestly.

## 0.4 desktop and development workflows

These are proposed additions. Begin with E1 and E2 after the core daily-use gates. Deliver each behind an independent setting or explicit command. Measure whether it saves steps in a real workflow.

### E1. Omarchy web apps

**Depends on R3, R7 and D2.** Add `omasium --app=<url> [--profile=<name>]`, a typed app launch request and a dedicated window mode. Route repeated launches through the existing application owner. Key single-instance activation by installed app ID and profile. Share the selected profile's persistent context and helper. Define back, reload, external-link routing, popup, origin display, permission prompts and return-to-browser behavior. Keep the current origin visible on an unexpected navigation.

Generate removable, per-user desktop entries with a matching Wayland app ID, icon and focus behavior. The reviewed Omarchy launcher uses an allowlist and a Chromium-specific window class calculation. Ship direct Omasium entries first. Propose upstream support for browser selection, launch, handoff and focus matching separately. Leave packaged Omarchy files untouched. Do not silently convert existing web apps.

**Pass when** a second launch focuses the right instance, two profiles stay distinct, links route correctly and the app survives closing the main window. Measure additional PSS and time to usable content for one and five apps. Uninstalling an entry must preserve profile data.

### E2. Project workspaces

**Depends on R3, D3 and D4.** Build on [ProjectLink and DesktopMapping](../crates/omasium-core/src/profile.rs). Let users select a Git working tree, T3 project or development machine label, assign a profile, add pin templates for review queues, issues, docs and staging, and optionally map a display and workspace slot. Preview changes and offer undo. Keep paths and display mapping local. Never run repository configuration automatically.

**Pass when** switching two projects restores their real tab sets and pins, a changed profile assignment affects future tabs only, and a moved repository, offline machine or unplugged display degrades gracefully. Unlinking preserves ordinary tabs and notes.

### E3. Inspect to Agent

**Depends on D6.** Add an owner action in [DevTools](../crates/omasium/src/shell/devtools.rs) and the element context menu. Collect a bounded node summary, selected computed styles and relevant recent error summaries for the current document. Preview the exact text. Exclude input values, hidden content, headers and request bodies. Offer copy or explicit delivery to the selected Agent tab without auto-submission. Cancel stale selection on navigation.

**Pass when** a fixture with two tabs and a changing DOM sends exactly the approved fragment to the selected destination, and cancellation, Private mode and document changes produce no delivery.

### E4. Native capture

**Depends on D6 and the live surface tests.** Expose viewport, element and full-page capture from the shell and supported catalog actions. Use the actual document scale and viewport, bound image size and tile tall pages where needed. Restore scroll and focus on success, failure and cancellation. Offer clipboard, file, a relative attachment in an owner note or an explicitly selected agent after preview.

**Pass when** image dimensions and reference pixels match for fractional scaling, sticky headers, scrolled elements and tall pages. Reject stale targets, avoid partial note references and clean up canceled files.

### E5. Per-site CSS

**Depends on D2.** Add a local per-site style editor with origin scope, a live preview, selector highlighting, reversible element hiding and a global disable switch. Apply early through the existing cosmetic-style path. Keep user styling independent of default Shield rules. Define inheritance and single-page navigation behavior explicitly. Start with CSS only and keep automatic sync off.

**Pass when** a rule survives restart, affects only the approved scope, and can be reverted even when it hides the page controls. Test bad selectors, subdomains, frames, theme changes and reset.

### E6. Local library search

**Depends on D2, D3 and D7.** Extend existing SQLite FTS across visited pages, bookmarks, saved articles, permitted excerpts and owner notes. Rank locally with source and profile labels. Provide filters, keyboard navigation, snippets, rebuild and deletion. Keep owner-only results out of external clients and the desktop launcher. Use incremental indexing with a bounded background queue.

**Pass when** the user can rediscover a saved article offline, open the correct version and remove it from every applicable index. Test simultaneous edits, opt-out, rebuild, interrupted indexing and the D7 latency budget.

### E7. Launcher integration

**Depends on R7 and E2.** Connect the existing [launcher snapshot builder](../crates/omasium-omarchy/src/launcher.rs) to application-wide tab events. Publish an opt-in, atomic, short-lived index of eligible ordinary tabs with minimal labels and stable focus IDs. Offer a launcher command to search and activate through the broker, then integrate with an Omarchy launcher provider or user-installed plugin. Refresh on move, title change and close. Clear the index on lock, shutdown and opt-out.

**Pass when** selecting a duplicate title activates the right window and workspace without opening another tab. Test stale selections, shell restart, lock, crash cleanup, Private exclusions, and operation without Omarchy installed.

## Packaging and release work

The v0.2.0 release retrospective reported successful builds for both architectures, verification of all 14 published assets, ARM64 Arch installation and a rendered fixture. ARM64 DEB/RPM payload inspection and Nix CLI execution were narrower checks. Keep graphical installation, upgrades and recovery as separate results.

### P1. Test the shipped package

**Start alongside R1.** Build once, identify the staged bytes by digest, then test those bytes. Preserve the fixes for shared workspace versioning, Arch epoch and prerelease ordering, and nFPM relative paths. Add automated comparisons of tag, workspace version, actual CLI version, manifest, native metadata, desktop entry and selected engine. Exercise the corrected ring-and-dot icon from the installed application menu as well as package contents.

| Channel | Required environment | Acceptance |
| --- | --- | --- |
| Portable archives | Both architectures in a clean home | Extract both formats, relocate, launch, check helper resources, CLI, MCP, links and media |
| Arch and Omarchy | Clean x86_64 Arch and real Asahi ARM64 | Build recipe as a regular user, install, upgrade from alpha and stable, switch source, remove and reinstall |
| DEB | Clean Debian and Ubuntu images for each claimed architecture | Resolve dependencies, launch a graphical session, exercise portal and download, upgrade and remove |
| RPM | Fedora and Nobara, plus a separate Bazzite deployment where supported | DNF install and upgrade, graphical launch, desktop entry, and an actual reboot and rollback for image-based systems |
| Nix | NixOS graphical environment for each claimed architecture | Evaluate and build the pinned flake, run CLI and browser, verify desktop paths, GPU and helper loading, switch generations |

Use disposable images for installation and migration, plus physical systems for GPU, suspend and input. Record untested combinations rather than assuming equivalent behavior across distributions. Validate a normal profile with saved articles, bookmarks, notes, two windows and a site login before and after the upgrade. Check that removal preserves user data and explain deliberate data erasure separately.

### P2. Keep upgrades continuous

- [Arch recipe](../packaging/arch/PKGBUILD) uses epoch 1. The [upstream Omarchy proposal](https://github.com/omacom/omarchy-pkgs/pull/6143) was still a draft at review. Agree a compatible epoch or documented transition with maintainers before recommending a channel switch. Extend [the Arch test](../scripts/test-arch-release.sh) to cover the actual downstream candidates, same-version package revisions, next stable, alpha-to-stable and switching in both directions. Check with `vercmp` and an installed-package upgrade. Avoid a silent downgrade or a permanently stranded user.
- At release time AUR registration was unavailable. Keep publication paused until a maintainer can register the package, establish publishing access and verify the first install. Add a visible paused or skipped outcome to [the workflow](../.github/workflows/release.yml). Resume stable-only publishing after a dry run. Verify generated metadata and upstream package visibility before advertising the command.
- Retain the verified manual Arch path in the meantime. Document how each channel receives updates, package conflicts and recovery. A one-off DEB, RPM or local Arch recipe needs an explicit update path. Avoid promising repository updates until a real upgrade succeeds.

### P3. Automate post-release maintenance and expand channels

**Depends on P1 and P2 for each affected channel.** After publication, verify the release manifest and both archive hashes. Generate one idempotent reviewable change for [flake.nix](../flake.nix), installation snippets, the changelog and support matrix. Reject missing assets and mixed versions. Exercise both Nix platforms and check all published examples again. Retrying a failed downstream job must not republish a tag.

- Prioritize a Flatpak feasibility package. Verify CEF subprocesses, isolation, Wayland DMA-BUF, portals, file selection, downloads, native integrations and updates. Submit to Flathub only with a documented support boundary and successful upgrade path.
- Evaluate COPR and nixpkgs submissions. For Debian and Ubuntu, assess a maintained signed APT repository. For RPM users, validate DNF repository onboarding, update and removal. Document who maintains each channel, how to recover and what to do if a build is delayed.
- Use the existing [CEF freshness workflow](../.github/workflows/cef-freshness.yml) and [maintenance policy](../SECURITY.md). Rehearse a runtime update from availability through build, both architectures, compatibility checks, downstream refresh and user notice. Record elapsed time against the 48–72 hour critical-update target. Never wait for a new channel to update an existing supported one.

### P4. Documentation, support and reproducible demos

**Start with R1 and maintain every release.** Keep the roadmap linked from the original implementation plan and retain historical test records. Maintain a single release matrix covering feature, entry point, runtime, platform, verification date, result, known limits, evidence and owner. Generate or check README claims, install commands, CLI help and completion, and the shortcut guide against it. Include first run, Lua examples, storage paths, retention and clearing, recovery, update channels, media limits and a troubleshooting flow.

Rework [record-demo](../scripts/record-demo) to wait for focus, the expected page, the selected palette command and overlay dismissal. Use a deterministic local web origin or pinned page for notes. Verify each depicted action in a clean profile. Keep illustration separate from acceptance evidence. Verify packaged branding, encode and independently decode the demo, then check actual uploaded playback in the candidate before claiming it works. Keep distribution listings and outreach aligned with tested versions.

Existing planning references from the release retrospective include BWB-1457, 1459 and 1461 for media and Asahi, BWB-1639 through 1647 for packaging and release verification, and BWB-1786 through 1792 for launch, directories, outreach, distribution and branding. Reconcile existing work before opening duplicates. Keep tracker integration failures separate from package failures.

## Verification commands

Run in a prepared checkout with the pinned Rust toolchain. These include intended gates that fail on the reviewed revision. The headless desktop scripts require their own dependencies. Run hardware and interactive checks separately.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets --features cef -- -D warnings
cargo test --locked --workspace --features cef --no-run
cargo test --locked --workspace --features cef
cargo build --locked --features cef
target/debug/omasium --check-engine
target/debug/omasium --check-surface
scripts/live-smoke
scripts/input-smoke
scripts/a11y-smoke
scripts/compat-probe --no-build sites-media-16k
```

Run `scripts/test-arch-release.sh` in an Arch build environment. Add dedicated multi-window recovery, configured-command, download, two-device sync and media-playback cases to the same CI entry points as they land. Run the installed binaries explicitly during package qualification. Store outputs by commit, architecture, engine, package digest and desktop session.

## Release evidence and rollback

1. **Every change.** Add a focused regression test, update the matrix and include live screenshots for visual changes. Keep engine-specific code behind typed IPC. For refactors, prove equivalent behavior before removing the old path.
2. **Every candidate.** Test both native targets with clean and upgraded profiles. Record pass, fail, untested or intentionally unsupported for each workflow. Attach test summaries, crash logs, performance measurements and known limitations with personal data removed. A passed library test does not qualify a user-facing feature.
3. **Stop promotion** for lost committed state, repeated startup failure, a broken install or upgrade on a claimed target, a failed required check, or a regression in the documented isolation boundaries. Keep a narrower release available where unrelated experimental work is unfinished. Explicitly identify what remains open.
4. **Before rollout.** Take a consistent backup via the SQLite backup interface or a completed checkpoint with the writer stopped. Preserve file-backed notes and settings alongside the database. Test migration interruption and a restore from the backup. An older binary must never write an incompatible newer schema.
5. **If a candidate regresses.** Pause affected distribution jobs, keep user data intact, revert the affected feature or publish a corrected package with a newer version, and retest the original reproduction. For an incompatible migration, restore a verified copy to a separate location and preserve newer work for reconciliation. Never overwrite newer notes or profiles automatically.
6. **Definition of done.** The relevant acceptance run passes on the artifact users receive, documentation describes the measured behavior, and the fallback or rollback has been exercised. Keep unresolved X playback, package-channel and hardware limitations visible until those exact paths pass.
