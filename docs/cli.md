# The omasium CLI

[Current implementation, verification and remaining work](implementation-status.md)

For the development build, see [CLI approval and grant status](implementation-status.md#let-a-local-agent-keep-working), [scoped snapshots, pagination and document references](implementation-status.md#find-a-form-on-a-long-page) and [multi-select editing](implementation-status.md#edit-a-multi-select-draft). These examples use the shipped `omasium-ctl call` syntax.

[Feature tree](features.md) · [Lua configuration](configuration.md) · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Decisions](decisions.md)

**Design target** — anything you can do in omasium should have a command. An unusual page interaction should be scriptable without waiting for a new browser release. This is a specification. The commands below illustrate the proposed syntax.

Build the CLI in Rust. Share action definitions, request types and event types with the [browser core](plan.md#rust-first). A short-lived command can talk to the running browser without loading Qt or Chromium. The browser checks permissions on every request.

## One command, three ways to work

1. **Direct verbs** for short tasks in a terminal, T3 or another client. Bare `omasium` launches a normal window. An approved client can open a page, inspect it and act across separate invocations.
2. **A complete action catalog** for the long tail. A new menu, keybinding, palette or desktop action gets a stable ID, argument and result schemas, applicable targets, required permission and event names. The CLI can call it immediately. New actions without a CLI mapping or a documented human decision point fail the release check.
3. **Programs** for workflows with loops, conditions, assertions and custom page logic. Run a Lua file or stream one over stdin. The program can call the catalog, keep handles, wait for events and return structured results. A separately authorized development session can evaluate page JavaScript and run custom tests.

The interface can express a request even when its caller lacks permission. For a human decision such as confirming a payment or approving a loan, the command opens the right browser surface and returns a pending request ID. The caller can observe completion and cannot approve itself.

## A terminal session

In one approved session, open a documentation page, find a link by its accessible name and wait for the heading on the next page. This example assumes the first command returns tab `t12`, the link matches once and the client has approval for input and capture. A script takes the tab ID from the JSON result.

```sh
omasium open https://doc.qt.io/qt-6/qguiapplication.html --json
omasium read t12 --format markdown
omasium click t12 --role link --name QScreen
omasium wait t12 --role heading --name "QScreen Class" --timeout 10s
omasium screenshot t12 --out qscreen.png
```

The same CLI can operate the browser itself. These examples assume an owner-authorized session and use the same action IDs as [Lua bindings](configuration.md).

```sh
omasium commands --json
omasium describe tab.open_beside --json
omasium call tab.open_beside --tab t12 --url https://doc.qt.io/qt-6/qscreen.html
omasium call rail.toggle --window w2
omasium call user.review_queue --window w2
omasium events --session current --jsonl
```

For a longer workflow, `omasium run review.lua --tab t12` executes a local program against a specific tab. `omasium run -` accepts stdin. Programs can compose native actions and named user commands, subscribe before a trigger, handle timeouts and write approved artifacts. They run outside the UI thread, inherit the caller's authority and stop on cancellation. Nothing requires a project, a resident agent or MCP.

## Coverage by release

The first release includes the action catalog and scripting model. Additional browser features extend the catalog when they ship. **Gated** operations require proof that the selected engine can perform and stop them correctly. The table describes coverage targets, not tested compatibility.

| Area | First release target | Gated or later |
| --- | --- | --- |
| Browser shell | Launch, list, activate, create, move, resize, detach, re-attach and close windows or tabs (including keybind/CLI-only floating Little Omasium `omasium --peek [--clipboard]` and `omasium open --background` per [routing-peek.md](routing-peek.md)). Control left rail, T3-style Right Panel (`About · Note · Read · Saved · Agent`, dock/overlay, `panel.maximize` / `panel.restore`, scoped `omarchy agent --inline` PTY), native Rust Shield (`omasium shield` status/mode/lists/zap), owner-only extension lifecycle & setup diagnostics (`omasium ext`, `omasium setup vault`, `omasium auth passkey-check` — strictly denied to external clients; vault autofill and passkeys stay human-only per [auth-extensions.md](auth-extensions.md)), downloads, media & native GPUI Picture-in-Picture (`omasium downloads`, `omasium media`, `omasium pip` per [downloads-media.md](downloads-media.md)), palette, Tab Overview, hover previews, Reader Mode, Copy as Markdown, zoom, find, audio mute, pins, previews, bounded 2-pane splits, restore and copy address. Request owner-only tools as a human decision. | Saved window pairs, optional archive rules and interactive [Omasium Lenses](lenses.md) (`omasium lens`). |
| Organization | Full programmatic control of workspaces, project links, Global Pins, top-level pins, Pinned Folders (create, rename, move, reorder, toggle, reset, hibernate, delete, Lua/CLI `folder.sync_items`), Quick Stash + atomic batch Undo, split pairs, Saved bookmarks (`omasium bookmark`), Reading List (`.md` + FTS5), owner-only Notes (`omasium note`, never exposed to external grants), profile assignments, desktop mappings, declarative site routing rules (`omasium route test\|list\|add\|remove` per [routing-peek.md](routing-peek.md)), memory hibernation, multi-device sync, commands and preferences. Search and manage unified Archive scopes (`Visited · Reading list · Saved · Notes · Downloads`). Offer owner-authorized HTML bookmark import and export. Route sensitive site settings and data removal through human confirmation. | Worktree discovery and suggested pins. |
| Navigation | Open, navigate, reload, back, forward, stop, follow redirects, select a frame, switch to a popup and handle ordinary page dialogs. | Engine-specific frame and worker controls. |
| Inspection | Read Markdown, text, visible DOM and accessibility snapshots. Query roles, labels, text, test IDs, CSS, attributes, values, geometry and computed styles within scope. | Full composed trees, including complex frames and shadow roots where supported. |
| Interaction | Click, double-click, hover, focus, fill, type, press chords, check, select, scroll and drag. Support pointer coordinates for canvas content. | Touch, pen, multi-touch and virtual devices. |
| Reliability | Auto-wait, explicit waits, assertions, timeouts, cancellation, batches, persistent sessions and event streams. | Recording, editable replay and trace comparison. |
| Files and capture | With a grant, capture a page, element or viewport, print PDF, choose upload inputs and save downloads to approved destinations. | Full-page stitching, video, clipboard and system picker integration. |
| Development | Inspect console output, page errors and request timing. Run custom Lua workflows. Provide a gated JavaScript evaluation path for isolated development tabs. | Test fixtures for network responses, offline mode, virtual time, viewport, locale, media, geolocation and other device emulation. |
| Supervision | Inspect grants and pending requests, watch, take over, hand back, disconnect and request a private step. Surface approvals to the owner. | Paired remote clients after a separate review. |
| Configuration | Show defaults, inspect effective values and their source, validate, reload, list bindings and invoke user commands. | Optional live reload on save. |

## When a command is missing

Suppose a team needs to compare two versions of an interactive chart. The command catalog already knows how to open a page, adjust its viewport, wait for a label and capture a region. A Lua workflow can loop over two versions and three viewport sizes and return six labelled artifacts. A user can give the workflow a name in Lua and launch it from the terminal, palette or keyboard.

If the chart exposes no useful elements, the same workflow can use pointer coordinates and image captures. In an authorized development profile, page JavaScript can also query the application's own test interface. If the engine cannot produce the requested capture, return the unsupported capability and the affected target. Never report success with an empty result.

## Automation semantics

- **Stable targets.** Address windows, tabs, frames and sessions by ID. Allow the focused tab as a convenience for interactive use. Resolve it once per command. A background client never inherits the user's current focus.
- **Two kinds of element reference.** A reference from a snapshot belongs to that document. A locator describes how to find an element again after a render. Require a single match for a single-target action. Return useful candidates for ambiguity. Recheck the target after navigation.
- **Wait for the right thing.** Check visibility, stability, enabled state and whether a pointer action will reach the target. Let callers wait on a URL, element state, text, response, popup, download or application event. Arm listeners before the triggering action. Retry observations within a deadline. Never repeat a submission on an uncertain outcome.
- **Composable output.** Keep data on stdout and diagnostics on stderr. Offer readable output, versioned JSON, JSON Lines for events and binary output for captures. Include request ID, target, status, result or error, and any outstanding decision ID. Keep stable exit statuses for success, pending approval, denial, unsupported operation, timeout, stale target and disconnection.
- **Discovery.** `omasium commands` lists public action definitions. `omasium describe <action>` explains parameters, examples, results and required grants. `omasium capabilities --tab t12` reports engine support separately from this session's permissions. Do not reveal other sessions' targets.
- **Long sessions.** Keep one-shot invocations cheap. Offer `omasium serve --stdio` for repeated local calls, event subscriptions and cancellation. The optional MCP adapter uses this same contract. Reconnects do not replay actions or recover expired authority.

## Who can do what

| Context | Scope |
| --- | --- |
| Owner automation | A person pairs a local controller and chooses the windows, profiles and browser actions it can manage. This enables shell automation in an ordinary Main window. A process cannot claim owner status with a flag. |
| External client | Starts in a fresh isolated session. Look-only access is the default. Approve an individual action or grant a named workflow the specific actions, sites and duration it needs. Keep active grants visible and revocable. |
| Development automation | Explicitly authorize a dedicated, disposable test profile for programmable page logic and diagnostics. File inputs and artifact destinations are explicit. Use a separate worker when stronger privileges are needed. |
| Organize grant | An explicit, separate, revocable approval (**"Organize tabs and folders"**) requested via `supervision.request_grant` with `{"scope":"organize"}`. Strictly separated from browsing grants (neither silently grants the other) and bound to verified peer executable + SHA-256 + `--client-id` + profile. Allows metadata-only `organization.snapshot` and `tab.list` (never cookies, page DOM/body, form drafts, owner-only `notes/`, vault, or Private windows), non-destructive rail folder management (`folder.create`, `folder.rename`, `folder.move`, `folder.reorder`, `folder.toggle`, `tab.move` into a folder, `tab.reorder`; `folder.delete` excluded), and atomic `organization.apply` (with safe `--dry-run` preview and intra-batch folder `ref`s) + own-batch-only `organization.undo`. Moving a tab never reloads it, and folders + membership persist across restarts. |

### Organizing tabs with an external client (`omasium-ctl`)

```sh
# Request the separate "Organize tabs and folders" approval in Omasium
omasium-ctl --json call supervision.request_grant --auth-kind external --client-id tab-organizer \
  --args '{"scope":"organize","reason":"Organize ordinary tabs into rail folders"}'
omasium-ctl --json call supervision.status --auth-kind external --client-id tab-organizer

# Inspect workspaces, folders and tabs (no page bodies, cookies, notes or Private windows)
omasium-ctl --json call organization.snapshot --auth-kind external --client-id tab-organizer

# Create a folder, move a tab into it without reloading, or apply + undo an atomic batch
omasium-ctl --json call folder.create --auth-kind external --client-id tab-organizer \
  --args '{"title":"Reading"}'
omasium-ctl --json call tab.move --auth-kind external --client-id tab-organizer \
  --tab tab_01... --args '{"folder_id":"fld_01..."}'
omasium-ctl --json call organization.apply --auth-kind external --client-id tab-organizer \
  --args '{"label":"Group reading","ops":[{"action":"folder.create","title":"Reading","ref":"reading"},{"action":"tab.move","tab_id":"tab_01...","folder_id":"reading"}]}'
omasium-ctl --json call organization.undo --auth-kind external --client-id tab-organizer --batch batch_01...
```
| Loan | Only the chosen text or region is shared. No page control, evaluation, capture or profile transfer. |
| Private step | Suspend outside commands, streams and capture. The person completes the step directly and chooses whether to resume. |

The browser checks each operation, including calls inside scripts, macros and batches. Ending access cancels pending operations and streams. A page script can have effects beyond a single click, so treat evaluation as a separate, broad grant and discard its development context on revocation. Never translate a narrow read or interaction grant into a script grant. If a target cannot be controlled safely, report the reason.

## Playwright as the benchmark & 3-layer automation architecture (`omasium-automation`)

Use the [Playwright CLI](https://github.com/microsoft/playwright-cli) as a reference for everyday commands, recording and running code. Compare deeper behavior against the library's [locators](https://playwright.dev/docs/locators), [actionability checks](https://playwright.dev/docs/actionability), [Page](https://playwright.dev/docs/api/class-page), [BrowserContext](https://playwright.dev/docs/api/class-browsercontext) and [network fixtures](https://playwright.dev/docs/network).

One shared Rust automation engine (`crates/omasium-automation`, running over the in-process CEF 158 CDP bridge with zero open debug ports by default) drives **three complementary surfaces**:

1. **Direct CLI (`omasium` / `omasium-ctl`) with Snapshot Refs + Composable Locators + Race-Free Compound Waits:**
   - Supports both compact ARIA snapshot refs (`omasium snapshot` → `@e14`) and chained Playwright-style locators (`role=dialog >> role=button[name="Save"]`, `text=`, `label=`, `placeholder=`, `testid=`, `css=`, `.filter()`, `.nth()`, Shadow DOM piercing, and cross-origin OOPIF frame targeting via `Target.setAutoAttach(flatten: true)`).
   - Enforces full **5-step actionability** before pointer/input actions: `attached` → `visible` → `2-frame stable bounding box` → `enabled` → `unoccluded hit-test`.
   - Arms event listeners *before* firing triggering actions via race-free compound flags (`--wait-download`, `--wait-popup`, `--wait-response`, `--wait-url`), plus live `console`, `network`, `trace`, and `video` streams.
2. **Playwright-Shaped Embedded Lua 5.4 Runtime (`omasium run script.lua` / `omasium run -`):**
   - Starts in `< 5 ms` with **zero Node.js / npm dependency**, inherits the caller's exact `omasium-broker` authority, and executes atomic multi-step loops, conditionals, retries, and assertions in one session.
   - Exposes a 1:1 Playwright-shaped API (`page:goto`, `page:locator`, `page:get_by_role`, `page:get_by_text`, `page:get_by_label`, `page:get_by_test_id`, `page:frame_locator`, `page:expect_download(fn)`, `page:expect_popup(fn)`, `page:expect_response(pattern, fn)`, `page:route(glob, handler)`, `page:wait_for_url`, `page:eval` [dev-profile gated], `page:screenshot`, `page:read_markdown`) alongside browser-shell primitives (`workspace`, `folder:sync_items`, `tab:split`, `shield`, `panel`).
   - User scripts in `~/.config/omasium/workflows/*.lua` register automatically as `user.<name>` in `Ctrl+K`, CLI, and Lua keybindings.
3. **Optional Gated Dev-Profile CDP Bridge (`omasium dev cdp-session --profile <dev-profile>`):**
   - Strictly restricted to an explicitly created, disposable development profile — **never** exposed on the user's signed-in `Main` profile, never bound to a public port, and terminated immediately on session revocation.
   - Allows existing Playwright (`chromium.connectOverCDP(...)`) / TypeScript / Python test suites to execute verbatim against Omasium's real CEF 158 engine when needed, without requiring Node.js for Omasium's own CLI or Lua automation.

The primary target remains the **actual omasium tab** the user can watch (with `Alt+T` human takeover and automatic Private Step suspension on passwords/passkeys/2FA). Start with the [CEF browser host](https://cef-builds.spotifycdn.com/docs/148.0/classCefBrowserHost.html) for page input, browser operations and in-process DevTools events. Check [accessibility updates](https://cef-builds.spotifycdn.com/docs/148.0/classCefAccessibilityHandler.html) against the current document. Keep engine calls behind typed Rust actions and the browser’s permission checks. Expose no raw debugging endpoint to ordinary clients. A different engine implements the same actions or reports a missing capability.

Verify response mocking, reliable frame targeting, actionability and tracing independently. Playwright documents [lower fidelity over CDP](https://playwright.dev/docs/api/class-browsertype#browser-type-connect-over-cdp) than its own protocol. A DevTools call alone cannot establish parity.

Run the same local fixtures through Playwright and omasium. Record results per operation and engine. If a required operation fails on a visible tab, treat that as a reason to revisit the embedding choice. A separate Playwright-driven test browser can serve as a reference. Never silently substitute it for the user's tab or claim drop-in Playwright compatibility.

## Release checks

1. Generate a coverage report from the action catalog. Every shipped UI action must be callable by an authorized owner or have a documented human decision step. Verify a new Lua command appears in the palette, CLI and keyboard guide when bound.
2. From a terminal alone, create a workspace with Main, open a review queue, pin it, preview a link, tile a reference, reset the pin and restore the window.
3. Test a local app that rerenders a form, opens a popup and downloads a report. Locate by role, fill once, wait for the new window and verify the resulting file. Repeat with a slow response and ambiguous controls.
4. Write a new multi-step workflow using only the public catalog and Lua. Exercise custom page logic in a development profile without adding a purpose-built command.
5. Interrupt a wait, a batch and a capture during takeover. Confirm no further input or output reaches the client. Verify the same behavior through MCP and confirm that a second client remains unaffected.
