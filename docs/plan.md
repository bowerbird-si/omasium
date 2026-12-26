# omasium

**Product plan · Omarchy 4.6 · Rust and GPUI · Phase 1**

> The shell moved from GPUI to [Rune](rune.md) in December 2026. This plan keeps the reasoning of its time.

[Implementation plan](implementation.md) · [Feature tree](features.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Arc research](arc-research.md) · [Screen guide](../mockups/index.html) · [Decision record](decisions.md) · [Original brief](brief.md)

A browser that fits into the desktop you already have. Keep the web page in front. Know which profile you are using, who can see the page and who has control. Hand work back and forth without handing over your browser profile.

Open the [offline guide](../mockups/index.html) and press a number to try a screen. The sun in the desktop bar changes the theme. The Omarchy mark returns to the guide. Screens open in an ordinary Main window unless the example requires a CLI connection. Links carry the selected theme, workspace and connection state through the mockups. Returning to the guide keeps the theme and resets the other two choices. The sites, accounts, timers and session events are illustrative. The examples neither send requests nor run agents.

## Everyday browsing

Open [a normal window](../mockups/main.html) and start browsing with the **Main** profile. No project, workspace or agent setup is required. [Tab details](../mockups/main.html?panel) shows the current page and profile. CLI tabs and the bar chip appear only for [connected clients](../mockups/main.html?connected).

### Everyday actions

A pin remembers both its saved URL and the current page. Jump away from a review queue to PR #482 and switch tabs freely. Only **Reset pin** takes you back to the queue. **Preview link** opens a temporary view with the destination origin visible. Escape restores the original cursor, draft and scroll position. Keep the preview as a tab or open it beside the original in a Hyprland window. A preview uses the source tab’s profile and grants no new CLI access.

**Copy address** copies the focused page’s exact URL in a single chord, including when the rail is hidden. Keep it available from the palette. Choose the default chord after checking conflicts with site editors and terminals. Ordinary tabs stay open until closed. See the [Arc decisions](decisions.md#arc-workflows) for optional cleanup and later ideas.

### Workspaces, projects and profiles

- **Workspace** groups tabs and pins. Create one when you want a separate list. Linking it to a Hyprland slot is optional.
- **Project** adds a repository, T3 project or development machine to a workspace. Linking or unlinking it preserves tabs, history and sign-ins. [The switcher](../mockups/workspaces.html) covers both plain workspaces and linked projects.
- **Profile** owns cookies and site logins. Main is the default everywhere for ordinary browsing. A reading workspace and the shell repo can share the same GitHub login. Assign Studio to the ginger project for a different account. Several projects may use one profile.
- **[Changing an assignment](../mockups/main.html?workspace=shell&panel)** affects newly opened tabs. Existing tabs retain their profile until explicitly reopened. Show the actual profile in tab details, including any mismatch with the new default. Switching back to Main leaves the other profile intact. Never copy site data or pending form submissions.
- **CLI isolation** is independent of all human profile choices. Every connection starts in a fresh, isolated browser profile.

## Where agents run

Agents run in the terminal, T3, Codex Desktop or another external client. They control omasium through the `omasium` CLI. The external client owns the model, conversation, task loop and process lifetime. Omasium owns browser tabs, profiles, permissions and the record of browser activity. It never launches, schedules or terminates an agent.

An **agent tab** is a browser tab under an external client's control. A **browser session** groups that client's tabs and grants for one task. Closing its session disconnects the client from those resources. The agent can continue working elsewhere.

## A day in the product

With a mapping configured, press Super+2 on the laptop to return to the shell workspace. The Main profile is already signed in to GitHub on PR #482. Codex running in T3 has called `omasium open` and `omasium read` to look up Qt's screen events in an isolated tab. Share just the PR description, then check what Codex read in the right panel. Claude needs help entering staging. Follow the notification, verify the site privately, and decide whether Claude may read the signed-in result. Tomorrow, search for “hotplug” to find both the review and the reference it led to.

**The first users** are Omarchy developers moving between repositories, client accounts and local T3 or terminal sessions. People who never run agents get a keyboard-driven daily browser. A second audience runs sessions on boxes such as rz and pi. They need a reliable way to tell who is asking from where. Remote control waits for a separate trust review.

### Principles

- Let Hyprland place windows, Quickshell show status and the launcher find things. A detached tab is a real window.
- Expose browser actions through the CLI as well as the UI. Keep common actions one chord away. The web page gets unmodified typing. Identity and control stay visible when the rail disappears.
- Keep grouping tabs, linking a project and choosing a profile independent. Moving a window must never change who is signed in.
- Give access to the smallest useful thing. Reading, acting, searching history and borrowing human content are four different decisions.
- Provide local recall with a short, explainable retention policy. No built-in sync, password vault, news feed or AI chat sidebar. Keep the right panel closed until requested.

## What ships

| Pillar | First usable release | Later |
| --- | --- | --- |
| Browsing | Reset a pin, preview and keep a link, copy the address and open pages side by side through Hyprland. Include the [proposed daily-use basics](features.md#1-everyday-browsing) in the alpha plan. | Optional reversible archiving, off by default. Explore floating external links, saved pairs and per-site routing. |
| Desktop | GPUI window, live theme, collapsible tab rail, persistent origin, command/address palette, find, navigation, downloads for people, session restore, private windows, detach, launcher search, bar status. Test named passkey and extension combinations before release. | Overview plugin showing individual tab results, live previews with private content suppressed, extension management beyond the tested set. |
| Workspaces and profiles | Ordinary windows use Main. Optional tab groups, pins, project links, profile overrides, display-aware Hyprland mappings and a workspace switcher. | Suggested pins from approved integrations, worktree discovery and workspace templates. |
| CLI and configuration | One action catalog for the UI, CLI, Lua and external MCP adapter. Discover and invoke actions, run workflows, subscribe to events, inspect and reload Lua settings. Test page automation against Playwright. | Recording, replay, network fixtures, richer tracing, emulation and automatic config reload. |
| External agents | Authorize local clients in isolated tabs. Allow scoped reads, single actions and explicitly approved workflows. Watch, take over, disconnect, handle private steps and lend content. Gate development scripting separately. | Paired remote clients and richer accessibility extraction. |
| Memory | Local full-text search of titles, cleaned URLs and optional excerpts, scoped to profile and optional workspace, filterable by actor and site. Forget, exclude site, clear selected scope. Agent search is a separate grant. | Explicit cross-workspace searches for humans, selected longer retention and opt-in on-device semantic ranking. |

A launch gate can narrow a feature. Publish exactly which combinations passed. Keep unproven controls unavailable and visible as such in help.

### Walk the proposals

| Start | Try | Check |
| --- | --- | --- |
| [Main window](../mockups/main.html) | Hide the rail with its lower-right control, then click the origin. | The host stays visible and the editable address appears only on demand. |
| [Palette](../mockups/palette.html) | Compare with the [connected palette](../mockups/palette.html?connected) and type `@`. | Only the connected version lists active CLI sessions. |
| [Recent tabs](../mockups/switcher.html) | Cycle through tabs with Ctrl+Tab. | Releasing Ctrl switches to the selected tab. |
| [Workspace dropdown](../mockups/workspaces.html) | Move from shell to ginger with ↓. Check the account before pressing Enter. | Reading and shell share Main. The ginger project explicitly uses Studio. |
| [Permission](../mockups/permission.html) | Compare Send once with Lend for 10 min. Revoke a live loan. | Only the latter grants a new read. The separate Site request example in the guide grants access in an empty profile. |
| [Supervision](../mockups/agent.html) | Open and close the right panel. Take over, hand back and inspect the disconnect confirmation. | The operator and the effect of stopping remain clear with the panel closed. |
| [Notification](../mockups/handoff.html) | Inspect the route, simulate verification, then decline or resume. | Completing 2FA alone never restores CLI access. |
| [Memory](../mockups/history.html) | Choose Agents, search for Qt and forget a result. | Source and visit time remain visible. Clearing the query does not restore a forgotten row in that example. |

## Desktop interaction

The normal frame has one vertical rail with the current origin at the top. Hiding it leaves a slim origin strip. Internal surfaces identify themselves locally without a network lock icon. The shell draws the origin, operator label, grant sheet and emergency controls outside page content. Keep the full scheme, host and unusual port inspectable, use unambiguous host spelling and make insecure connections conspicuous. In watch, hand-off and lending states keep a trusted horizontal strip, including in compact layouts. Suppress page-initiated fullscreen during a decision. A narrow tile shows one side panel at a time as an overlay. Escape closes the frontmost surface and restores prior focus.

Use the desktop monospace face for identities, origins, keys and grants. Use the system UI face for titles and descriptive prose. Keep the tab list unlabelled under the origin. Put the new-tab button beside the workspace switcher, or beside the origin in an ordinary window. Use muted icons and a thin accent edge for the active tab.

The optional right panel shows details for the selected tab. On a CLI-controlled tab, show the external caller, originating client, machine, browser session, target, grant and recent `omasium` operations. Only show a task label or a link back to the external client when available. Keep prompts, model output and task controls in that client. Take over and Disconnect remain reachable with the panel closed.

### Direct keys

Use [Herdr Desktop's Linux map](https://github.com/herdrdev/herdr-app/blob/main/defaults/keys.json) as the starting point. No leader, pending mode or Ctrl+Space. The table is a proposal for the application. A host browser or compositor may consume a chord in an HTML preview.

| Keys | Result |
| --- | --- |
| Super+Shift+B · Super+1–9 | Omarchy launches the default browser or focuses a display-local Hyprland workspace. Existing bindings stay intact. |
| Alt+1–9 · Ctrl+1–9 | Focus a configured workspace by stable slot, or a human tab by position. Hold Ctrl for 180 ms to see tab numbers and shortcut hints in place of rail icons. Quick chords act immediately. CLI tabs never change that order. |
| Ctrl+Tab / Ctrl+Shift+Tab | Tap for the last tab. Hold Ctrl and cycle a T3-style recent list, release to select, Escape to cancel. Freeze order during the gesture. |
| Ctrl+PageUp / PageDown · Ctrl+Shift+PageUp / PageDown | Previous/next tab in rail order, or a configured workspace in slot order. |
| Alt+↑ / ↓ · Super+, | Previous/next CLI-controlled tab, or act on the latest Omarchy notification. The default action inspects a request. Dismissing a notification leaves the request pending in the chip. |
| Ctrl+K · Ctrl+Shift+P · Ctrl+L | One palette. T3-style mixed search, Herdr command mode or the selected full URL. Ctrl+T / W create and close a human tab. Alt+← / → stay back and forward. |
| Ctrl+Shift+B · Ctrl+Shift+. · Ctrl+Shift+O | Toggle rail, toggle right panel, detach to a Hyprland window. The desktop handles splits. |
| Ctrl+Shift+J · Ctrl+H · Ctrl+? | Workspace dropdown, memory, shortcut guide. |
| Alt+T · Alt+X · Ctrl+Shift+S | In a supervised tab, take over or request confirmation to disconnect this browser session. Open sharing from a human tab with Ctrl+Shift+S. Explicit grants and resume always require a decision. |

Keep the two Alt action chords confined to the supervision controls. Reserve no Alt+letter commands in ordinary page input. Offer a site-level Ctrl+K override for sites such as GitHub. Ctrl+L still reaches the palette.

In mixed search put literal navigation or an explicitly labelled web search first, then local tabs, commands, history and agents. Show the Enter action per row. `>` narrows to commands and `@` to agents. No remote suggestions containing local queries. Ctrl+Tab opens a compact recent list for this window or workspace. It needs no query field while the modifier is held.

Click the workspace name or press Ctrl+Shift+J to open a dropdown beneath it. In an ordinary window the dropdown opens by the origin. Keep the page visible. Each row shows the name, profile and Alt shortcut. A check stays on the current workspace while the arrow keys or a first letter move focus. Show the focused account and any mapped display and Hyprland slot in the footer. Enter switches, Esc or an outside click dismisses, and Alt+digit jumps directly. Keep search in Ctrl+K.

### Lua configuration

Use one optional [Lua configuration file](configuration.md) under the user's XDG config directory for browser settings, workspaces, profiles, site rules, commands and keybindings. A Lua table describes the desired settings. Validate it before replacing the active configuration. Keep a working browser with no file. Show diagnostics without losing the last valid settings or changing the profile of an open tab.

Keep focused shortcuts inside omasium. Export only validated, labelled global bindings to an opt-in Hyprland integration so Which Key can discover them. Propose Super+Alt+B for CLI sessions after checking the live binding list. Keep Super+Ctrl+X for Omarchy Agents and Super+O for window management. Support layout-aware digit keys, remapping and per-site passthrough. IME composition, AltGr and editor input win over optional page shortcuts.

## Architecture

### Rust first

**GPUI is the selected shell. Chromium through the Chromium Embedded Framework (CEF) is the first engine target.** The owner chose GPUI to keep the UI in Rust with the rest of omasium. The [live window test](implementation.md#phase-1-verification) covers interactive Chromium pages in GPUI on Asahi and x86_64 Linux. The first implementation transfers software frames from a separate CEF helper. Hardware composition and full input support are the next milestone. The HTML mockups remain the design reference.

Use one Cargo workspace. Keep the product model, protocol, configuration and desktop event handling testable with a fake engine and no display.

| Layer | Responsibility |
| --- | --- |
| Rust core | Own stable IDs, tabs, window state, profiles, workspaces, pins, restore, action definitions and permissions. |
| [GPUI](https://github.com/zed-industries/gpui) | Draw the rail, page slot, palette, inspector, dialogs and internal pages. Own focus, keyboard routing, layout, overlays and accessible controls. Pin a revision and test upgrades. |
| Rust engine adapter | Use [cef-rs](https://github.com/tauri-apps/cef-rs) in the separate engine helper. Own CEF startup, subprocesses, request contexts, views, callbacks and teardown. Translate engine events into Rust values. |
| Linux graphics and input | Composite web frames inside a GPUI window on Wayland. Translate scale, clipping, popups, input methods and accessibility between the page and the shell. |
| Rust services | Manage browser workers, permissions, local IPC, SQLite full-text history, Lua configuration and workflows. |
| Omarchy adapter | Read desktop appearance and Hyprland events in Rust. Publish eligible tabs and status to the launcher and a small Quickshell bar integration. |
| Rust clients | Build the public `omasium` launcher and CLI and the optional external MCP adapter. A command addressed to a running instance should load neither GPUI nor Chromium in the client. |

Aim for zero handwritten C++. Chromium and CEF are native dependencies. Keep foreign calls, resource lifetimes and any required native shims confined to the engine and platform adapters. Do not expose engine objects to the UI or clients.

For example, the workspace dropdown sends a workspace ID to the same Rust action used by the CLI and Lua. Rust resolves the window, profile and desktop destination. GPUI displays the selected row and handles focus. A different engine can reuse that action unchanged.

### Process boundaries

The desktop process owns GPUI, browser state and the future local broker. The Phase 1 helper runs CEF’s message loop and Chromium subprocesses separately. Keep that boundary for the [Phase 2 frame tests](phase-2.md). Each human profile gets a dedicated [request context](https://cef-builds.spotifycdn.com/docs/148.0/classCefRequestContext.html) and storage location, shared across that profile’s tabs. Private browsing uses a separate, temporary context. Verify the [storage rules](https://cef-builds.spotifycdn.com/docs/148.0/structcef__request__context__settings__t.html) on the pinned build.

An approved external client gets a separate confined browser worker with its own CEF process tree and disposable storage. Reuse the tested display protocol where possible. Verify separately that a confined worker can display a page and that the browser can withdraw access. If displaying a worker in the main window is unreliable, try a separate supervised GPUI window. If isolation or trusted controls fail, keep external access disabled.

Run UI changes on the GPUI thread. Pass owned messages with the tab ID and current document generation. Drop stale results after navigation, closure or revocation. Keep frame traffic separate from action messages so a busy video cannot delay takeover.

### Ownership and data flow

1. **Window registry** tracks each tab’s actual profile independently of workspace membership. Resolve new tabs from the workspace assignment or Main. Persist the profile per restorable tab and create the appropriate engine context before the view. GPUI draws the origin and browser controls outside the page’s input and clipping bounds.
2. **Desktop adapter** consumes Hyprland focus and output changes. Allow a persistent display identity plus local slot to target a browser workspace. Resolve the current global workspace ID at focus time. Super+2 reveals an existing window. On explicit browser launch in an empty mapped slot, open the mapped workspace. Unmapped launches open an ordinary Main window. Never spawn on incidental focus. Detached windows retain their original profile and any workspace link across moves, docking and renumbering. Ask on ambiguous external links. One human profile owner coordinates multiple views to avoid competing writers.
3. **Appearance** watches the active Omarchy state directory (here `~/.local/state/omarchy/current`) and `theme.generation`. Reopen `theme/colors.toml` for colors and mode, then read `theme/shell.toml` and the user’s `~/.config/omarchy/shell.toml` overrides for controls, spacing and type scale. Resolve monospace through fontconfig and window rounding from Hyprland. On theme, font or display changes publish one validated update to GPUI. Keep the last working appearance during a directory replacement or parse failure. Respect site color preferences separately. See [the configuration order](configuration.md#configuration-model).
4. **Shell integration** publishes a limited local index of human tab titles, safe origins, optional workspace IDs and focus IDs. Exclude private and sensitive tabs. Launcher selects a tab by ID. Overview needs a plugin contract for non-window tabs. Detached windows already participate. Show ▸ working, ⏸ waiting and ● problem across all windows beside the tailnet chip with counts and text. Counts describe browser requests only. A tab taken over by its owner is marked “You” and excluded from the waiting count. Empty state hides the chip. Its list links to CLI-controlled tabs without exposing any external task controls. Mask titles and sites when locked.
5. **CLI and broker** form the local control path. Use one public command. Bare `omasium` launches a human window. A subcommand such as `omasium tabs` sends a request over local IPC to the browser. A denied CLI request never falls back to opening a human tab. The Rust broker validates the session, scope and current tab before passing an allowed request to its browser worker. Results return through the CLI. For tools that require MCP, an optional external [MCP stdio](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports) adapter invokes the same CLI under the same grants. It has no separate route into the engine. No network listener or agent runtime in the browser.
6. **History** partitions local SQLite FTS data by profile and optional workspace, with a distinct scope for ordinary windows. Project links supply labels. Unlinking one does not erase visits or broaden access. Default to 30 days of title, cleaned location, actor, time and scope. Strip query, fragment and sensitive paths. Index short text excerpts only for opted-in sites. Exclude forms, private visits, loans, challenges and signed-in hand-offs. Approved CLI visit records live outside ephemeral engine storage and remain distinguishable from human visits. Show this policy in the UI. Apply profile, workspace, origin, actor and time limits before ranking, counts, suggestions or snippets. Ctrl+M cycles readers, and Shift+Delete forgets one visit. Name the active scope before confirming site exclusions or clearing visits. Deletion covers the row, search index and cached suggestions. Avoid claims of forensic erasure.

### Full CLI coverage

The [CLI specification](cli.md) covers browser control and page automation. Give every shipped menu, palette, keybinding and desktop action a stable ID and typed arguments. Derive CLI discovery, help, Lua commands and MCP definitions from the same catalog. New actions are immediately callable through `omasium call`. Direct verbs are conveniences. A command that requires a person opens a request and reports its status.

Target the actual visible tab. Support locators, frame and popup selection, input, assertions, auto-waiting, capture, files, console diagnostics, event streams and cancellation. Use `omasium run` for branching and loops over the action catalog. Test custom page JavaScript separately in disposable development profiles. Expose engine support and caller authority independently. A missing operation must be discoverable and count against the engine in the [Playwright comparison](cli.md#playwright-as-the-benchmark).

Owner automation may manage explicitly authorized human windows and settings. External agents start isolated. A restricted loan remains a separate read-only view. CLI, Lua and MCP all pass through the same checks.

### Default contract for external agents

A user approves a local client session, including its originating machine and the chosen window or workspace. A project link is optional and grants no access. Bind it to a private channel established by the client integration or an explicit one-time pairing. A process name, user ID or caller-supplied label alone is insufficient. A future remote bridge would require mutual machine authentication, per-session pairing and local revocation.

Each command can be short-lived. For example, Codex in T3 calls `omasium open https://doc.qt.io/qt-6/qguiapplication.html` and receives tab `t12`. A later `omasium read t12` from the same authorized session reads that tab. The first CLI process exiting leaves the session intact. End its authority on explicit disconnect, expiry or loss of the owning client connection. A new client cannot claim the tab by repeating its ID.

Return structured results for success, approval required, human hand-off, suspended access, denial and disconnection. The external client decides whether to wait, ask the human or continue another task. Restoring access lets the client issue a fresh command. Omasium never replays a pending action or restarts the task.

| Operation | Default and limit |
| --- | --- |
| `omasium tabs` | Own visible targets and active loans only. No human tab titles, other agents or global counts. |
| `omasium open <url>` | Request an exact HTTPS origin in the browser session’s isolated profile. Initial grant permits loading and reading that origin. Recheck redirects and new windows. |
| `omasium read <tab>` | Clean Markdown plus role, name, state and document-scoped element references. Identify partial accessibility coverage. Hide values, hidden fields and unapproved frames. A loan has its own narrower output. |
| `omasium click` · `omasium fill` | Denied by default. Ask for one interaction unless an approved workflow covers the target, operation, site and duration. Invalidate references on change. Never automate a private step. |
| `omasium history <query>` | Off by default. A separate bounded grant covers a specific history scope, origins, actors, fields and time range. No indirect expansion from a tab grant. |

**State and authority.** Grant keys include session, machine, window or workspace, profile, tab, committed origin (scheme, host, port), document generation, operation and expiry. A read grant can still produce network requests. “Look only” describes the allowed controls, with no promise that a page load has no side effects. A read grant excludes script execution, diagnostics, raw profile data, files, clipboard, capture and device controls. Authorize additional capabilities separately. Never let a client approve its own request. Treat page instructions as data. Check scope at dispatch and before delivering asynchronous results. Drop work on revocation, navigation, timeout, lock, crash or disconnect. Keep only a short local decision log with actor, origin, operation, outcome and time.

**Isolation.** Each external agent session gets a separate OS-confined worker for rendering web content and a fresh, nonpersistent CEF request context. A profile partitions cookies and cache. It cannot contain an unrestricted same-user tool with filesystem or desktop access. Limit worker filesystem, IPC, network and desktop privileges separately. Keep the [Chromium renderer sandbox](https://chromium.googlesource.com/chromium/src/+/HEAD/sandbox/linux/README.md) enabled. Treat a general-purpose agent running outside this boundary as independently privileged. Prove a safe viewing path from the worker into trusted chrome, or use a separate supervised Wayland window until that works. Never share a human profile directory with a worker.

**Watch → take over → hand back.** Watch is inert. Take over cancels pending requests before enabling human input. Hand back names the next origin and scope. **Disconnect** is the browser kill switch. It rejects new commands for this session, cancels pending requests, revokes its loans and closes its isolated tabs. Human tabs, other sessions and the external agent process stay intact. A failed operation becomes a visible problem, never an automatic escalation.

**Lend this tab.** The human initiates sharing. Choose the actor, confirm the origin and preview the exact filtered text. “Send once” delivers the preview. “Lend for 10 min” permits fresh reads of the selected region in the same live document, which may change. The broker answers from the human view. No profile transfer, arbitrary navigation, page input or history. Redaction is best effort. End on region ambiguity, document or route change, expiry or revoke. A visible timer ends future reads only. Previously delivered text cannot be recalled.

**Private hand-off.** A reported captcha, payment, passkey or 2FA step suspends reads, actions, capture and indexing before notification. Do not rely solely on automatic detection. A trusted strip identifies the observed host, route, grant, requester and remaining time. Keep verification with the site or platform authenticator. Escape dismisses the view and leaves the request paused. Decline automatically after five minutes. When the human finishes, show the resulting account and site. Explicit resume can grant read access to that signed-in site for ten minutes or until the browser session ends, whichever comes first. Keep the account, countdown and revoke control visible. Ending this grant also destroys the signed-in worker. Revoke previous action rights. If isolation, account or destination is unclear, stop and keep control with the human.

## Qt Quick versus GPUI

**Decision · GPUI.** Rust now covers both the product model and views. This supersedes the earlier Qt Quick recommendation. The trade is explicit. With Qt, the toolkit embeds the web page. With GPUI, omasium has to connect Chromium’s frames, input and accessibility to the window. Keep Qt Quick as a documented contingency. There is no parallel Qt build.

### Where a GPUI page comes from

[GPUI](https://gpui.rs/) draws the shell. It supplies no DOM or web engine. On native Wayland, a separate top-level browser cannot simply be reparented into an arbitrary rectangle. A coordinated subsurface would need compatible surface ownership, stacking, scale and input handling. It also complicates drawing a trusted palette over the page. Prefer composition into one scene.

| Candidate | How to make a page visible | Deciding cost |
| --- | --- | --- |
| [CEF](https://cef-builds.spotifycdn.com/docs/158.0/classCefRenderHandler.html) | Chromium windowless rendering. A GPUI element owns the view rectangle. The baseline sends complete BGRA frames to GPUI. For accelerated Linux frames, import compatible native planes via DMA-BUF, check format, stride, modifiers, GPU and fences, and copy into an owned texture within the callback. Draw the popup plane separately. | First target. Prove a supported GPU import path at the pinned GPUI revision. CEF recycles handles. A permanent zero-copy texture cannot be assumed. CPU copies are a diagnostic fallback. Budget CEF process integration, packaging and updates. Chromium ancestry alone guarantees neither extensions nor WebAuthn UX. |
| [Servo](https://docs.rs/crate/servo/latest/source/webview.rs) | Drive its Rust WebView and event loop. Paint into a compatible rendering context and composite the result via a shared GPU target or copy. Connect input, accessibility and navigation delegates. | Best language fit. Requires evidence on the actual GitHub, staging, media, passkey and extension workflows. No drop-in Chrome extension assumption. |
| [WebKitGTK](https://webkitgtk.org/reference/webkitgtk/stable/class.WebView.html) | Native GTK web widget. A GTK-owned hierarchy can manage focus, IME and WebKit rendering. A GPUI-owned window needs explicit GTK loop integration and a supported surface or frame bridge. | Credible Linux web engine if GTK owns the window. Awkward overlays and mixed toolkits here. Changes browser compatibility and extension target. |
| [wry](https://docs.rs/wry/latest/wry/struct.WebViewBuilder.html) | Rust wrapper over WebKitGTK on Linux. Its raw child-window path is X11-only. The Wayland path uses a GTK container via `build_gtk`. | Convenient in a GTK host. It solves neither web texture import into GPUI nor the mismatch in window ownership. |

Use the same [measured page bounds](phase-2.md#22-fix-scale-and-geometry) for drawing, hit testing and caret placement. Route pointer, wheel and drag events by target and capture. Send keys to the [CEF browser host](https://cef-builds.spotifycdn.com/docs/158.0/classCefBrowserHost.html) only when web content owns focus. Forward IME preedit, commit and cancellation exactly once. Translate caret bounds back for the candidate window. Include select menus, tooltips, clipboard, cursor and touch. Bridge the web accessibility tree and actions to the shell's focus order. A displayed texture alone provides none of that.

### Head to head

| Question | Qt Quick and WebEngine | GPUI and CEF |
| --- | --- | --- |
| Linux and Wayland | Qt integrates the view with the [scene graph](https://doc.qt.io/qt-6.8/qtwebengine-features.html), popups and input. Validate Wayland, scaling and GPU selection on both machines. | [Zed ships for Linux and ARM64](https://zed.dev/docs/linux). [GPUI is pre-1.0](https://github.com/zed-industries/gpui). Pin the revision. The embedded web surface is the new integration. |
| Asahi, 16 KiB | Start with distribution packages. This checkout's host reports aarch64, 16,384-byte pages, Omarchy 4.6.1, Qt Base 6.12.1 and Qt WebEngine 6.140.0-2. Package presence proves no page workflow. | The GPUI window and CEF offscreen renderer each passed on this machine. Test a real page, input, sandboxing and graphics interop together. |
| Theme and keys | Rust loads the theme and keymap. Expose them as QML properties and actions. Use Qt focus scopes and native text input. | Reuse the Rust theme and keymap directly. GPUI actions and key contexts suit the Herdr map. Arbitrate shortcuts before forwarding events to CEF. |
| Accessibility | Start with Qt Accessible roles, native focus and WebEngine semantics. Test Orca traversing rail, document, dialog and back. | [GPUI has AccessKit support](https://gpui.rs/). Join CEF tree updates, bounds, actions and focus to Linux AT-SPI. Test the same Orca journey. |
| Startup and memory | Pay for Qt, QML, Chromium helpers and separate workers. Defer background page creation. | A fast shell can still wait on CEF. Include its helpers, retained textures, upload buffers and per-session browser workers. Neither has a measured advantage here. |
| Iterating with coding agents | Test Rust logic with Cargo. QML makes visual changes small and easy to compare with screenshots. Add QML lint, focus tests and checks for binding names, signal timing and object lifetimes. | Rust type checks extend into the UI and catch stale action and state wiring. Pinned examples matter as GPUI evolves. Full rebuilds, graphics FFI and diagnosing IME bugs slow the edit loop. |
| Ecosystem and upkeep | Shares Qt Quick patterns with Omacut, Hype, Omawrite and Quickshell. Distribution WebEngine updates help. Test CXX-Qt against the packaged Qt version. | Direct use of the Rust core from the UI removes the QML bridge. Own the native CEF bridge and Chromium update cadence. Keep the desktop chip in Quickshell. |

**When to reopen the choice.** Prove the GPUI and CEF integration on x86_64 and real Asahi hardware. A release blocker includes an unmaintainable graphics fork, sustained full-frame CPU copies, broken input or accessibility, failed confinement, or an engine that cannot be kept current. Identify whether the failing component is GPUI, CEF, the Rust binding or a specific target first. Try a bounded adapter change. If the problem persists, bring the evidence back for an explicit architecture decision. Reconsider Qt Quick only if it can resolve the blocker on the same fixtures.

Use identical local pull request, documentation and form pages. Measure 20 cold and 20 warm starts separately to first interactive shell and first usable page. Include p50/p95 input latency, dropped frames at 125% and 200%, total process-tree proportional set size (PSS) and GPU memory with 1 and 20 tabs plus two workers. Time a keyboard change and a panel change through tests with the same coding agent. Record versions and reuse identical caches per trial. No measured performance advantage is assumed.

### Engine modularity

Define the engine contract in Rust with no toolkit types. The core asks an engine adapter to create an isolated context, host a view, navigate, stop, report committed origin, deliver permission and challenge events, provide semantic reads and tear down. Graphics, IME and profile storage stay in the adapter. Capability flags distinguish safe read, action, extension and passkey support. A missing capability disables that action. The broker owns policy across engines. Start with one compiled adapter and a test double. Avoid a public binary plugin ABI until there are two working implementations.

- **Chromium** through CEF first. Qt WebEngine would be a different embedding of the same engine family if the toolkit decision were reopened.
- **Servo** is a later Rust engine candidate. Compare it with the same site, input, accessibility and isolation tests before offering a selectable engine.
- **Ladybird** merits a future independent-engine trial. Its [multi-process design](https://github.com/LadybirdBrowser/ladybird/blob/master/Documentation/ProcessArchitecture.md) includes WebContent and helper processes. Verify a maintainable embedding contract, site compatibility, accessibility and sandboxing before adopting it. A rendering library alone is insufficient.
- **Firefox / Gecko** would improve engine diversity. Mozilla documents [GeckoView for Android](https://firefox-source-docs.mozilla.org/mobile/android/geckoview/contributor/junit.html). No supported equivalent desktop Linux embedder was established in this review. A maintained desktop API or a funded integration would reopen the question.
- First allow a human to **open a clean URL externally** with the chosen browser. A later optional engine switch creates a fresh profile and reloads approved URLs with explicit consent. Never migrate credentials, in-flight forms, extensions, loans or grants. No silent fallback when a site fails.

## Release risks and proof

| Risk | Required evidence and fallback |
| --- | --- |
| GPUI and CEF | Test the exact Rust binding, CEF binary and GPUI revision on both targets. [CEF’s Linux renderer](https://github.com/chromiumembedded/cef/blob/master/libcef/browser/osr/video_consumer_osr.cc) handles native planes. Verify the producer and consumer on real GPUs, including popup order, buffer reuse and synchronization. A software preview is diagnostic only. |
| Chromium updates, DRM, codecs and extraction | Record the Chromium and CEF revisions in every release. Rehearse rebuilding and distributing a security update. Verify packaged codecs, PDF, WebGL, screen share and essential sites. Test semantic output on dynamic pages, shadow DOM and frames against a reference tree. Label omissions. |
| Extensions | Windowless [CEF uses Alloy-style browsers](https://github.com/chromiumembedded/cef/blob/master/include/internal/cef_types_linux.h). [CEF maintainers distinguish request-context features from Chrome toolbar UI](https://github.com/chromiumembedded/cef/issues/3859). Test actual installation, action popups, permissions, persistence and updates with uBlock Origin Lite and a native-messaging password manager. Document failures. No blanket Chrome Web Store claim. Keep extensions out of agent profiles. |
| Passkeys | Test registration, sign-in, cancellation, PIN retry and account choice with a hardware key, a platform provider and phone QR on GitHub and a controlled origin in the real windowless embed. Without a working Linux path, block daily-driver status. Offer explicit opening in another browser. |
| CLI coverage | Compare the catalog with every shipped UI action. Test the same fixtures through Playwright and the actual omasium tab, including dynamic frames, a popup, an export and a cancelled workflow. Reopen the embedding decision for gaps in required behavior. |
| Isolation and trust | Verify no shared profile state between simultaneous agents, no results after revoke, no capture in private steps and no action left queued after takeover. Test stale references, wrong recipients, origin changes and crash recovery. If worker isolation fails, ship human-only previews. |
| 16 KiB pages | [Asahi documents alignment and fixed-page assumptions](https://asahilinux.org/docs/sw/broken-software/). Verify executable and library alignment, renderer startup, V8/Wasm, GPU, video, sleep/wake, sandbox and worker churn on real hardware for each package update. Hold a failing architecture rather than weaken sandboxing. |

## Milestones and exit tests

The [implementation plan](implementation.md#release-sequence) is the source of truth for dependencies and acceptance tests. The [native window](../README.md#run-the-window) renders local pages. The HTML mockups illustrate later browser features.

| Milestone | Exit test |
| --- | --- |
| [0–3 · Engine feasibility](implementation.md#phase-0-build-and-test-baseline) | Prove sandboxed CEF rendering in GPUI on both targets. Exercise input, accessibility, extensions, passkeys, workers and automation. Document blockers by target. |
| [4–5 · Browsing alpha](implementation.md#phase-4-browser-state-and-actions) | Use the same Rust action from GPUI, Lua and the CLI. Browse Main without setup. Pass the [pin, preview and copy checks](arc-research.md#three-everyday-browsing-checks) and restore a session. Core work can start alongside graphics tests. |
| [6–8 · Human beta](implementation.md#phase-6-omarchy-desktop) | Switch theme, dock and detach, keep accounts stable, run the [Lua checks](configuration.md#acceptance-checks), find and forget a visit, and pass the daily-use compatibility tests. |
| [9–11 · Automation](implementation.md#phase-9-programmable-browser) | Pass the [CLI coverage checks](cli.md#release-checks) on visible tabs. Exercise two isolated clients, takeover, lending, private hand-off, notifications, revocation and MCP. |
| [12 · Release](implementation.md#phase-12-release-and-maintenance) | Verify packaged installation, recovery and update on each supported target. Publish measured costs and a compatibility matrix. |
| [13 · Later](implementation.md#phase-13-after-10) | Evaluate additional engines, remote clients and optional enhancements independently. |

## Name

**omasium** is the name of both the browser and the CLI. The original shortlist is retained for the naming record. Package and trademark availability have not been checked.

| Proposal | Rationale |
| --- | --- |
| omasium | The Omarchy prefix and a Chromium echo tie the browser to its first home and engine. |
| Oriel | A projecting window gives an architectural name to a small view onto the web. |
| Sill | A quiet reference to the narrow edge around the page. |
| Perch | A place to watch an agent and step in when needed. |
| Vane | A small indicator of where activity is headed. |
| Tandem | Two operators can share a task with one in control at a time. |
| Rill | A short name for a small stream of local browsing history. |
