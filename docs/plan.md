# omasium

**Product plan · Omarchy 4.6 · design stage**  
[Screen guide](../mockups/index.html) · [Decision record](decisions.md) · [Original brief](brief.md)

A browser that fits into the desktop you already have. Keep the web page in front. Know which project owns it, who can see it and who has control. Hand work back and forth without handing over your browser profile.

Open the [offline guide](../mockups/index.html) and press a number to try a screen. The sun in the desktop bar changes the theme. The Omarchy mark returns to the guide. Each file starts from an independent example. The sites, accounts, timers and session events are illustrative. The examples neither send requests nor run agents.

## A day in the product

Press Super+2 on the laptop to return to the shell project. The right GitHub account is already on PR #482. Codex is looking up Qt's screen events in its own tab. Share just the PR description, then check what Codex read in the right panel. Claude needs help entering staging. Follow the notification, verify the site privately, and decide whether Claude may read the signed-in result. Tomorrow, search for “hotplug” to find both the review and the reference it led to.

**The first users** are Omarchy developers moving between repositories, client accounts and local T3 or terminal sessions. People who never run agents get a keyboard-driven daily browser. A second audience runs sessions on boxes such as rz and pi. They need a reliable way to tell who is asking from where. Remote control waits for a separate trust review.

### Principles

- Let Hyprland place windows, Quickshell show status and the launcher find things. A detached tab is a real window.
- Keep common actions one chord away. The web page gets unmodified typing. Identity and control stay visible when the rail disappears.
- Treat a project as a stable combination of work, account and place. Moving a window must never change who is signed in.
- Give access to the smallest useful thing. Reading, acting, searching history and borrowing human content are four different decisions.
- Provide local recall with a short, explainable retention policy. No built-in sync, password vault, news feed or AI chat sidebar. The right panel follows work already in progress.

## What ships

| Pillar | First usable release | Later |
| --- | --- | --- |
| Desktop | Qt Quick window, live theme, hideable numbered rail, persistent origin, command/address palette, find, navigation, downloads for people, session restore, private windows, detach, launcher search, bar status. Test named passkey and extension combinations before release. | Overview plugin showing individual tab results, live previews with private content suppressed, extension management beyond the tested set. |
| Projects | Explicit repo, T3 project or box association, pinned PRs, tracker and deploy/staging links, persistent human profile per project by default, display-aware Hyprland mappings, recent-tab and project switchers. | Suggested pins from approved integrations, opt-in shared accounts, worktree discovery and project templates. |
| Agents | Local MCP and `ob`, isolated tabs, scoped reads, individually approved input, watch, take over, kill, hand-off, one-shot sharing and time-limited reading. A right panel shows task, authority, activity and return to session. | Paired remote sessions, repeated action grants only after audit, richer accessibility extraction where supported. No implied trust from tailnet membership. |
| Memory | Local full-text search of titles, cleaned URLs and optional excerpts, separated by project, actor and site. Forget, exclude site, clear project. Agent search is a separate grant. | Explicit cross-project searches for humans, selected longer retention and opt-in on-device semantic ranking. |

A launch gate can narrow a feature. Publish exactly which combinations passed. Keep unproven controls unavailable and visible as such in help.

### Walk the proposals

| Start | Try | Check |
| --- | --- | --- |
| [Main window](../mockups/main.html) | Hide the rail with its lower-right control, then click the origin. | The host stays visible and the editable address appears only on demand. |
| [Recent tabs](../mockups/switcher.html) | Arrow through tabs, then open Projects and select ginger. | The preview names the account before the selected workspace gains focus. |
| [Permission](../mockups/permission.html) | Compare Send once with Lend for 10 min. Revoke a live loan. | Only the latter grants a new read. The separate Site request example in the guide grants access in an empty profile. |
| [Supervision](../mockups/agent.html) | Open and close the right panel. Take over, hand back and inspect the kill confirmation. | The operator and the effect of stopping remain clear with the panel closed. |
| [Notification](../mockups/handoff.html) | Inspect the route, simulate verification, then decline or resume. | Finishing 2FA alone never restarts the agent. |
| [Memory](../mockups/history.html) | Choose Agents, search for Qt and forget a result. | Source and visit time remain visible. Clearing the query does not restore a forgotten row in that example. |

## Desktop interaction

The normal frame has one vertical rail with the current origin at the top. Hiding it leaves a slim origin strip. Internal surfaces identify themselves locally without a network lock icon. The shell draws the origin, operator label, grant sheet and emergency controls outside page content. Keep the full scheme, host and unusual port inspectable, use unambiguous host spelling and make insecure connections conspicuous. In watch, hand-off and lending states keep a trusted horizontal strip, including in compact layouts. Suppress page-initiated fullscreen during a decision. A narrow tile shows one side panel at a time as an overlay. Escape closes the frontmost surface and restores prior focus.

Use the desktop monospace face for identities, origins, keys and grants. Use the system UI face for titles and descriptive prose. Give each selected row one accent edge.

The optional right panel borrows the task context of T3 and Codex Desktop. It answers “what is happening here?” with the session, target, current grant, last actions and an explicit route back to the originating tool. It never accepts a chat prompt. Keep stop and takeover reachable with the panel closed.

### Direct keys

Use [Herdr Desktop's Linux map](https://github.com/herdrdev/herdr-app/blob/main/defaults/keys.json) as the starting point. No leader, pending mode or Ctrl+Space. The table is a proposal for the application. A host browser or compositor may consume a chord in an HTML preview.

| Keys | Result |
| --- | --- |
| Super+Shift+B · Super+1–9 | Omarchy launches the default browser or focuses a display-local Hyprland workspace. Existing bindings stay intact. |
| Alt+1–9 · Ctrl+1–9 | Focus a project by stable slot, or a human tab by its visible number. Agent rows never renumber human tabs. |
| Ctrl+Tab / Ctrl+Shift+Tab | Tap for the last tab. Hold Ctrl and cycle a T3-style recent list, release to select, Escape to cancel. Freeze order during the gesture. |
| Ctrl+PageUp / PageDown · Ctrl+Shift+PageUp / PageDown | Previous/next tab in rail order, or project in slot order. |
| Alt+↑ / ↓ · Super+, | Previous/next agent, or act on the latest Omarchy notification. The default action inspects a request. Dismissing a notification leaves the request pending in the chip. |
| Ctrl+K · Ctrl+Shift+P · Ctrl+L | One palette. T3-style mixed search, Herdr command mode or the selected full URL. Ctrl+T / W create and close a human tab. Alt+← / → stay back and forward. |
| Ctrl+Shift+B · Ctrl+Shift+. · Ctrl+Shift+O | Toggle rail, toggle right panel, detach to a Hyprland window. The desktop handles splits. |
| Ctrl+Shift+J · Ctrl+H · Ctrl+? | Project switcher, memory, shortcut guide. |
| Alt+T · Alt+X · Ctrl+Shift+S | In a supervised tab, take over or request kill confirmation. Open sharing from a human tab with Ctrl+Shift+S. Explicit grants and resume always require a decision. |

Keep the two Alt action chords confined to the supervision controls. Reserve no Alt+letter commands in ordinary page input. Offer a site-level Ctrl+K override for sites such as GitHub. Ctrl+L still reaches the palette.

In mixed search put literal navigation or an explicitly labelled web search first, then local tabs, commands, history and agents. Show the Enter action per row. `>` narrows to commands and `@` to agents. No remote suggestions containing local queries. Ctrl+Tab opens a compact recent list for this project. It needs no query field while the modifier is held. The project switcher groups tabs by project and previews the destination account and display before focus. Direct slot keys skip both lists.

Only global actions use labelled Hyprland Lua bindings so Which Key can discover them. Propose Super+Alt+B for the browser agent list after checking the live binding list. Keep Super+Ctrl+X for Omarchy Agents and Super+O for window management. Put global and focused action definitions in one user-owned Lua file loaded by Hyprland, with an exported data-only map for the browser's shortcut guide. Avoid executing repository Lua. Support layout-aware digit keys, remapping and per-site passthrough. IME composition, AltGr and editor input win over optional page shortcuts.

## Architecture

### Ownership and data flow

1. **Window and project registry** in C++ owns stable project, window and tab IDs. Qt Quick draws the rail, page slot, overlays and panel. A [WebEngineView](https://doc.qt.io/qt-6/qml-qtwebengine-webengineview.html) occupies the page slot. Select the profile before constructing the view. Keep the bridge between web content and privileged UI closed.
2. **Desktop adapter** consumes Hyprland focus and output changes. Map a persistent display identity plus local slot to a preferred project. Resolve the current global workspace ID at focus time. Super+2 reveals an existing window. On explicit browser launch in an empty mapped slot, open the mapped project. Unmapped launches ask or use the chosen personal default. Never spawn on incidental focus. Detached windows retain their original project and profile across moves, docking and renumbering. Ask on ambiguous external links. One human profile owner coordinates multiple views to avoid competing writers.
3. **Appearance** watches the current theme directory and generation under `$XDG_STATE_HOME/omarchy/current` (default `~/.local/state/omarchy/current`). Reopen `theme/colors.toml` after atomic replacement, map semantic roles and mode, and resolve the configured monospace font through fontconfig. Reapply on font change. Keep last good values if parsing fails. Respect site color-scheme preferences separately. Mockups use the packaged Gruvbox dark tokens and a Flexoki Light day variant.
4. **Shell integration** publishes a limited local index of human tab titles, safe origins, project and focus IDs. Exclude private and sensitive tabs. Launcher selects a tab by ID. Overview needs a plugin contract for non-window tabs. Detached windows already participate. Show ▸ working, ⏸ waiting and ● problem across projects beside the tailnet chip with counts and text. A tab taken over by its owner is marked “You” and excluded from the waiting count. Empty state hides the chip. Its list links to agent tabs and can live within the existing Agents panel. Mask titles and sites when locked.
5. **Broker** owns agent identity, grants, revocation and sanitized events. Rust is a good fit for a small CLI and [MCP stdio](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports) adapter. Keep one versioned local protocol and one decision point regardless of client language. No externally listening control port. The UI can outlive a disconnected client. The client's permissions cannot.
6. **History** uses a separate SQLite FTS index per project. Default to 30 days of title, cleaned location, actor, time and project. Strip query, fragment and sensitive paths. Index short text excerpts only for opted-in sites. Exclude forms, private visits, loans, challenges and signed-in hand-offs. Agent visits in allowed projects are deliberately recorded outside their ephemeral engine storage. Show this policy in the UI. Apply project, origin, actor and time limits before ranking, counts, suggestions or snippets. Ctrl+M cycles readers, and Shift+Delete forgets one visit. Confirm site exclusions and whole-project deletion. Deletion covers the row, search index and cached suggestions. Avoid claims of forensic erasure.

### Agent contract

The CLI and MCP expose the same operations. A local Claude, Codex, Grok or T3 session receives an identity bound to a browser-approved launch and transport, including the machine and session. A process name, user ID or caller-supplied label alone is insufficient. Prefer a private inherited channel or a one-use pairing approved in the shell. Keep a user-only local socket for discovery. A remote bridge would require mutual machine authentication, explicit per-session pairing and local revocation.

| Operation | Default and limit |
| --- | --- |
| `ob tabs` | Own visible targets and active loans only. No human tab titles, other agents or global counts. |
| `ob open <url>` | Request an exact HTTPS origin in a fresh agent profile. Initial grant permits loading and reading that origin. Recheck redirects and new windows. |
| `ob read <tab>` | Clean Markdown plus role, name, state and document-scoped element references. Identify partial accessibility coverage. Hide values, hidden fields and unapproved frames. A loan has its own narrower output. |
| `ob click` · `ob fill` | Denied by default. Ask for the precise target and one action in an agent-owned document. Invalidate references on change. Never automate a private step. |
| `ob history <query>` | Off by default. A separate bounded grant covers project, origins, actors, fields and time range. No indirect expansion from a tab grant. |

**State and authority.** Grant keys include session, machine, project, profile, tab, committed origin (scheme, host, port), document generation, operation and expiry. A read grant can still produce network requests. “Look only” describes the allowed controls, with no promise that a page load has no side effects. Keep arbitrary script execution, browser debugging, cookies, file access, clipboard, uploads, downloads and device permissions outside the API. Treat page instructions as data. Check scope at dispatch and before delivering asynchronous results. Drop work on revocation, navigation, timeout, lock, crash or disconnect. Keep only a short local decision log with actor, origin, operation, outcome and time.

**Isolation.** Each agent run gets a separate OS-confined browser worker and a new [off-the-record profile](https://doc.qt.io/qt-6/qquickwebengineprofile.html). A profile partitions cookies and cache. It cannot contain an unrestricted same-user tool with filesystem or desktop access. Limit worker filesystem, IPC, network and desktop privileges separately. Keep the [Chromium renderer sandbox](https://doc.qt.io/qt-6/qtwebengine-platform-notes.html) enabled. Treat a general-purpose agent running outside this boundary as independently privileged. Prove a safe viewing path from the worker into trusted chrome, or use a separate supervised Wayland window until that works. Never share a human profile directory with a worker.

**Watch → take over → hand back.** Watch is inert. Take over cancels pending requests before enabling human input. Hand back names the next origin and scope. Kill stops this browser run, closes its worker tabs and revokes its loans. It leaves the external T3 session and human tabs intact. A failed operation becomes a visible problem, never an automatic escalation.

**Lend this tab.** The human initiates sharing. Choose the actor, confirm the origin and preview the exact filtered text. “Send once” delivers the preview. “Lend for 10 min” permits fresh reads of the selected region in the same live document, which may change. The broker answers from the human view. No profile transfer, arbitrary navigation, page input or history. Redaction is best effort. End on region ambiguity, document or route change, expiry or revoke. A visible timer ends future reads only. Previously delivered text cannot be recalled.

**Private hand-off.** A reported captcha, payment, passkey or 2FA step suspends reads, actions, capture and indexing before notification. Do not rely solely on automatic detection. A trusted strip identifies the observed host, route, grant, requester and remaining time. Keep verification with the site or platform authenticator. Escape dismisses the view and leaves the request paused. Decline automatically after five minutes. When the human finishes, show the resulting account and site. Explicit resume can grant read access to that signed-in site for ten minutes or until the run ends, whichever comes first. Keep the account, countdown and revoke control visible. Ending this grant also destroys the signed-in worker. Revoke previous action rights. If isolation, account or destination is unclear, stop and keep control with the human.

## Qt Quick versus GPUI

**Choose Qt Quick with Qt WebEngine for the first release.** Keep Rust available for the broker clients. GPUI deserves a real comparison with CEF because that pairing keeps Chromium compatibility in play. A Zed-like list, crisp focus state and tight type are possible with either toolkit.

### Where a GPUI page comes from

[GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui) draws the shell. It supplies no DOM or web engine. On native Wayland, a separate top-level browser cannot simply be reparented into an arbitrary rectangle. A coordinated subsurface would need compatible surface ownership, stacking, scale and input handling. It also complicates drawing a trusted palette over the page. Prefer composition into one scene.

| Candidate | How to make a page visible | Deciding cost |
| --- | --- | --- |
| [CEF](https://cef-builds.spotifycdn.com/docs/148.0/classCefRenderHandler.html) | Chromium windowless rendering. A GPUI element owns the view rectangle. Upload dirty regions from BGRA paint buffers for a baseline. For accelerated Linux frames, import compatible native planes via DMA-BUF, check format, stride, modifiers, GPU and fences, and copy into an owned texture within the callback. Draw the popup plane separately. | Strongest alternative. Prove a supported GPU import path at the pinned GPUI revision. CEF recycles handles. A permanent zero-copy texture cannot be assumed. CPU copies are a diagnostic fallback. Budget CEF process integration, packaging and updates. Chromium ancestry alone guarantees neither extensions nor WebAuthn UX. |
| [Servo](https://docs.rs/crate/servo/latest/source/webview.rs) | Drive its Rust WebView and event loop. Paint into a compatible rendering context and composite the result via a shared GPU target or copy. Connect input, accessibility and navigation delegates. | Best language fit. Requires evidence on the actual GitHub, staging, media, passkey and extension workflows. No drop-in Chrome extension assumption. |
| [WebKitGTK](https://webkitgtk.org/reference/webkitgtk/stable/class.WebView.html) | Native GTK web widget. A GTK-owned hierarchy can manage focus, IME and WebKit rendering. A GPUI-owned window needs explicit GTK loop integration and a supported surface or frame bridge. | Credible Linux web engine if GTK owns the window. Awkward overlays and mixed toolkits here. Changes browser compatibility and extension target. |
| [wry](https://docs.rs/wry/latest/wry/struct.WebViewBuilder.html) | Rust wrapper over WebKitGTK on Linux. Its raw child-window path is X11-only. The Wayland path uses a GTK container via `build_gtk`. | Convenient in a GTK host. It solves neither web texture import into GPUI nor the mismatch in window ownership. |

With CEF, schedule Chromium's message pump alongside GPUI. Convert logical coordinates to physical pixels on resize and fractional scale changes. Forward pointer, wheel, drag, focus and key events to the [browser host](https://cef-builds.spotifycdn.com/docs/148.0/classCefBrowserHost.html) only when the page owns focus. Forward IME preedit, commit and cancellation exactly once. Translate caret bounds back for the candidate window. Include select menus, tooltips, clipboard, cursor and touch. Bridge the web accessibility tree and actions to the shell's focus order. A displayed texture alone provides none of that.

### Head to head

| Question | Qt Quick and WebEngine | GPUI and CEF |
| --- | --- | --- |
| Linux and Wayland | Qt integrates the view with the [scene graph](https://doc.qt.io/qt-6.8/qtwebengine-features.html), popups and input. Validate Wayland, scaling and GPU selection on both machines. | [Zed ships for Linux and ARM64](https://zed.dev/docs/linux). [GPUI is pre-1.0](https://github.com/zed-industries/zed/blob/main/crates/gpui/README.md). Pin the revision. The embedded web surface is the new integration. |
| Asahi, 16 KiB | Start with distribution packages. This checkout's host reports aarch64, 16,384-byte pages, Omarchy 4.6.1, Qt Base 6.12.1 and Qt WebEngine 6.140.0-2. Package presence proves no page workflow. | Validate the Rust binary, CEF distribution, subprocesses, native dependencies and graphics interop on the same hardware. Zed running would prove only the shell path. |
| Theme and keys | C++ parses TOML into QML properties. Use focus scopes, shortcuts and native text input. | Rust deserializes TOML into reactive theme state. GPUI actions and key contexts suit the Herdr map. Arbitrate shortcuts before forwarding events to CEF. |
| Accessibility | Start with Qt Accessible roles, native focus and WebEngine semantics. Test Orca traversing rail, document, dialog and back. | [GPUI has AccessKit support](https://github.com/zed-industries/zed/blob/main/crates/gpui/src/_accessibility.rs). Join CEF tree updates, bounds, actions and focus to Linux AT-SPI. Test the same Orca journey. |
| Startup and memory | Pay for Qt, QML, Chromium helpers and separate workers. Defer background page creation. | A fast shell can still wait on CEF. Include its helpers, retained textures, upload buffers and per-run workers. Neither has a measured advantage here. |
| Iterating with coding agents | QML makes visual changes small and easy to compare with screenshots. Provide typed model fixtures, QML lint and focus tests. Agents must check C++ ownership, signal timing and API versions. | Rust type checks catch stale action and state wiring. Cargo tests suit protocol work. Pinned examples matter as GPUI evolves. Full rebuilds, graphics FFI and diagnosing IME bugs slow the edit loop. |
| Ecosystem and upkeep | Shares Qt Quick patterns with Omacut, Hype, Omawrite and Quickshell. Distribution WebEngine updates help. Version and test the Rust IPC boundary. | One Rust workspace could share types with MCP and `ob`. CEF still brings a native bridge and separate security updates. Budget a maintainer for both. |

**What would change the choice?** Compare identical local PR, docs and form fixtures on x86_64 and real Asahi. Measure 20 cold and 20 warm starts separately to first interactive shell and first usable page. Include p50/p95 input latency, dropped frames at 125% and 200%, total process-tree proportional set size (PSS) and GPU memory with 1 and 20 tabs plus two workers. Time a keyboard change and a panel change through tests with the same agent. Record versions and reuse identical caches per trial.

Switch to GPUI + CEF if it passes the same sandbox, isolation, passkey, extension, IME, accessibility and update gates, has a maintainable accelerated path on both targets, and either resolves a Qt blocker or beats Qt by at least 20% on p95 first usable page or settled memory without a material regression elsewhere. The 20% threshold is a proposed reason to accept the extra integration work. Neither stack has been benchmarked for omasium.

### Engine modularity

Keep the product model independent of Qt view types. The shell asks an engine adapter to create an isolated context, host a view, navigate, stop, report committed origin, deliver permission and challenge events, provide semantic reads and tear down. Graphics, IME and profile storage stay in the adapter. Capability flags distinguish safe read, action, extension and passkey support. A missing capability disables that action. The broker owns policy across engines. Start with one compiled adapter and a test double. Avoid a public binary plugin ABI until there are two working implementations.

- **Chromium** through Qt WebEngine first. CEF would be a different embedding of the same engine family.
- **Ladybird** merits a future independent-engine trial. Its [multi-process design](https://github.com/LadybirdBrowser/ladybird/blob/master/Documentation/ProcessArchitecture.md) includes WebContent and helper processes. Verify a maintainable embedding contract, site compatibility, accessibility and sandboxing before adopting it. A rendering library alone is insufficient.
- **Firefox / Gecko** would improve engine diversity. Mozilla documents [GeckoView for Android](https://firefox-source-docs.mozilla.org/mobile/android/geckoview/contributor/junit.html). No supported equivalent desktop Linux embedder was established in this review. A maintained desktop API or a funded integration would reopen the question.
- First allow a human to **open a clean URL externally** with the chosen browser. A later per-project engine switch creates a fresh profile and reloads approved URLs with explicit consent. Never migrate credentials, in-flight forms, extensions, loans or grants. No silent fallback when a site fails.

## Release risks and proof

| Risk | Required evidence and fallback |
| --- | --- |
| Chromium version, DRM, codecs and extraction | Track [Qt's Chromium version and patch level](https://doc.qt.io/qt-6/qtwebengine-overview.html), verify packaged codecs, PDF, WebGL, screen share and essential sites. Test semantic output on dynamic pages, shadow DOM and frames against a reference tree. Label omissions. Block affected features if version or semantics cannot be supported. |
| Extensions | The [Qt extension manager](https://doc.qt.io/qt-6.10/qwebengineextensionmanager.html) introduced local Manifest V3 loading in 6.10. Check the shipped build for enablement after restart, action popups, permissions, a content blocker such as uBlock Origin Lite and a password manager with native messaging. Publish a tested list and an update policy. No promise of Store installation or broad compatibility. Keep extensions out of agent profiles. |
| Passkeys | [WebAuth UX requests](https://doc.qt.io/qt-6/qml-qtwebengine-webenginewebauthuxrequest.html) require application UI. Test registration, sign-in, cancellation, PIN retry and account choice with a hardware key, a platform provider and phone QR on GitHub and a controlled origin. If no supported path works, block daily-driver status. Offer a human external-browser path. |
| Isolation and trust | Verify no shared profile state between simultaneous agents, no results after revoke, no capture in private steps and no action left queued after takeover. Test stale references, wrong recipients, origin changes and crash recovery. If worker isolation fails, ship human-only previews. |
| 16 KiB pages | [Asahi documents alignment and fixed-page assumptions](https://asahilinux.org/docs/sw/broken-software/). Verify executable and library alignment, renderer startup, V8/Wasm, GPU, video, sleep/wake, sandbox and worker churn on real hardware for each package update. Hold a failing architecture rather than weaken sandboxing. |

## Milestones and exit tests

1. **Design review, now.** Walk the linked HTML in both themes. Find the owner of any tab, switch projects, revoke a loan and decline a hand-off by keyboard. No engine implementation in this phase.
2. **Feasibility.** Run the compatibility and isolation tests above before promising parity. Compare GPUI + CEF on the same fixture if Qt fails a gate or the alternate path has a maintainer. Record the engine decision.
3. **Daily human use.** A full workday across two accounts and a dock cycle, restart and detach without losing project identity. Confirm live theming, launcher focus, direct bindings and accessibility.
4. **Supervised local runs.** Two local agents can read separate sites, request input, be interrupted and resume only on explicit consent. Verify the chip and panel agree through cancellation and failure.
5. **Recall and release.** Re-find the PR by agent and date. Prove excluded data stays absent and deletion propagates. Publish measured costs and a compatibility matrix for each architecture. Decide whether to proceed to remote pairing.

## Name

**omasium** is the owner's choice. Keep `ob` as the short interface from the brief. The following proposals are retained for the naming record. Availability has not been checked.

| Proposal | Rationale |
| --- | --- |
| omasium | The Omarchy prefix and a Chromium echo tie the browser to its first home and engine. |
| Oriel | A projecting window gives an architectural name to a small view onto the web. |
| Sill | A quiet reference to the narrow edge around the page. |
| Perch | A place to watch an agent and step in when needed. |
| Vane | A small indicator of where activity is headed. |
| Tandem | Two operators can share a task with one in control at a time. |
| Rill | A short name for a small stream of local browsing history. |
