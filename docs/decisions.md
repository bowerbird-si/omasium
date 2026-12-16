# omasium · Decision record

[Feature tree](features.md) · [Product plan](plan.md) · [Implementation plan](implementation.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Arc research](arc-research.md) · [Screen guide](../mockups/index.html)

## Owner decisions

- **Name** — omasium, lowercase. The alternatives in the plan preserve the initial naming exercise.
- **Repository** — the owner chose the Bowerbird GitHub organization. Its account slug is [bowerbird-si](https://github.com/bowerbird-si). The intended repository is `bowerbird-si/omasium` with `main` as the default branch. Visibility is undecided.
- **Language** — the owner wants as much of omasium as practical written in Rust. This supersedes the original C++ core proposal. Keep Lua as the user configuration and scripting language.
- **Shell** — the owner selected GPUI after reviewing the Qt comparison and Omarchy theming. Keep the whole application UI in Rust. Chromium through CEF is the proposed first engine integration, subject to the tests below.
- **CLI name** — replace the original brief’s `ob` with `omasium` for both launch and commands such as `omasium read t12`. It takes a few more keystrokes, but someone reading a T3 log knows which program ran. Avoid a second installed alias. The name resolved to no existing command in the local shell during planning.
- **CLI scope** — the owner wants Playwright-level flexibility and control of the browser itself. The early list of six commands is a starting point. Every shipped action needs an owner-callable command or an explicit human decision step. Include scripting, discovery and event streams from the start. Report real engine limitations and validate against the [CLI release checks](cli.md#release-checks).
- **Authority** — replace the initial blanket exclusions with explicit capabilities. Separate owner automation, isolated external clients, development scripting and narrow loans. A granted workflow can perform repeated actions within its scope. A private step still belongs to the human.
- **Lua** — the owner requested Lua configuration. Use the same [user-owned file](configuration.md) for settings, workspace links, profile assignments, keys and named commands. Keep custom workflows separate from configuration evaluation. Export validated global binding data to Hyprland. The browser remains usable without a config file.
- **Optional workspaces** — start with an ordinary window. A workspace can group tabs by itself or link to a project. Hyprland mapping remains an independent choice. [Arc users described both simple and multi-account setups](arc-research.md).
- **Main by default** — the owner superseded the original per-project profile default. Share Main across ordinary windows and projects unless the user assigns a different profile. New tabs follow the assignment. Existing tabs retain their sign-in. Agent sessions remain isolated regardless of the human default.
- **Direct keys** — the initial mapping followed the Omarchy terminal configurations. The owner ruled out a two-step prefix and clarified Herdr **Desktop**. Its [actual defaults](https://github.com/herdrdev/herdr-app/blob/main/defaults/keys.json) put projects on Alt+digits, tabs on Ctrl+digits, agent navigation on Alt+↑/↓ and the sidebar on Ctrl+Shift+B. Use Alt+digits for configured browser workspaces, including linked projects. Ctrl+Space stays available to the page and the input method.
- **Navigation** — Ctrl+Tab opens a T3-style [recent list](../mockups/switcher.html). Ctrl+PageUp/Down follows visible order. Keep Ctrl+K for mixed search and Ctrl+Shift+P for commands.
- **Project switching** — the owner found the centred picker too similar to the command palette. Anchor a [workspace dropdown](../mockups/workspaces.html) to the rail and leave the page visible. One row per workspace shows its profile and shortcut. The footer follows focus so the user can check the account and desktop destination before switching. Keep recent tabs in Ctrl+Tab.
- **Browser first** — a normal window opens with the page and a plain tab rail. With no CLI activity, omit the CLI section and chip entirely. The T3 example is a project page showing external session activity. The browser has no agent launcher or composer.
- **External agents** — the owner clarified that agents control omasium through the CLI. Earlier wording such as “Stop Codex” conflated the browser session with the agent process. The terminal or T3 runs the agent. Omasium can suspend access to a tab or disconnect a browser session. Only the external client can stop its agent. MCP remains an optional external adapter that calls the same CLI.
- **Right panel** — a collapsible tab inspector. In ordinary use it shows the current page, profile and any linked workspace. A CLI-controlled tab adds the caller, browser grants and recent requests. Open it for [watching](../mockups/agent.html), close it for [ordinary work](../mockups/main.html). Leave the conversation with the agent's existing client.
- **Modularity** — keep the shell independent of the rendering engine. The owner approved the [Phase 0.1 window](implementation.md#first-three-changes) before adding CEF.

## Rust and the shell

The earlier plan kept Qt Quick for composition and used CXX-Qt to connect a Rust core. The owner then chose GPUI. This moves the UI into the same Rust workspace as the core, keeps the same action types through the view layer and removes the QML bridge from the browser. The desktop chip can still be a Quickshell plugin. The [toolkit comparison](plan.md#qt-quick-versus-gpui) retains Qt as a contingency.

In Phase 0.1 we chose `gpui-base` for the address editor so the prototype can use an existing text input with selection, focus and input method support. Omasium draws the surrounding controls and resolves two local addresses. This lets us exercise keyboard input and live theme changes independently of Chromium. The [Asahi checks](implementation.md#phase-01-verification) cover shell rendering. Page composition and input method testing inside a site remain open.

**Where we disagree with Fable.** Fable favored Qt for the integration it provides. We accept its diagnosis of the engineering cost and choose to own that work for a Rust UI. Test accelerated display, input methods, accessibility, popup placement and a confined worker before relying on GPUI for everyday use. A software frame in a window proves little about those workflows. The later decision replaces the earlier 20% benchmark threshold for switching toolkits.

**Why start with CEF.** It keeps Chromium as the first compatibility target. [Rust bindings](https://github.com/tauri-apps/cef-rs) and the [browser host’s DevTools methods and events](https://cef-builds.spotifycdn.com/docs/148.0/classCefBrowserHost.html) make the proposed CLI credible. Windowless extension UI, passkeys and GPU page composition still need evidence. The first adapter can change independently of the shell.

**Why an optional helper in Phase 0.2.** The GPUI window stays usable if the runtime is missing or the loader fails. The [package check](implementation.md#phase-02-verification) runs in `omasium-cef`, which also handles Chromium's child entry point. The About screen requests the actual library versions in the background. The explicit `--check-engine` command starts and stops the package without loading a page.

**What counts as a repeatable render.** Phase 0.3 adds `--check-fixture` to load a single embedded review in a disposable profile. Every platform gets the same bytes. The browser reports that the page checks passed, then the Rust callback verifies a pixel that only appears after success. This catches blank or stale frames without depending on font rasterization. A full pixel comparison would make font and driver differences part of the test. The [verification record](implementation.md#phase-03-verification) separates this result from GPUI composition and user input.

**Why keep Chromium in a separate process for Phase 1.** The existing helper owns CEF’s message loop, subprocess entry and disposable profile. A private socket carries typed commands, events and bounded software frames. That leaves GPUI responsive to a renderer failure and keeps the shell build independent of libcef. The [live tests](implementation.md#phase-1-verification) demonstrate recovery on both CPUs. Full-frame copies and softer 2× page text are the costs of this first implementation. Phase 2 will test sharing GPU buffers across the same boundary.

**Where to start Phase 2.** The [Asahi probe](phase-2.md#what-we-know) observed accelerated frame delivery and a scale mismatch independent of GPUI. Treat CEF output resolution, GPU ownership and GPUI drawing as three separate tests. The Linux renderer skips surface draws, while the Vulkan backend already has a single-plane import function. Try an isolated GPUI drawing change with a synthetic texture before committing to any long-lived fork. The first accelerated design copies into an image owned by the helper during the callback and shares that image with the host. This keeps the browser controls independent of CEF’s buffer lifetime.

**Why two local origins.** The journal and note form use distinct registered `omasium` hosts. This exercises real Chromium commits, keyboard focus, page history and address changes with deterministic content. The address editor and helper both restrict navigation. The observed renderer sandbox is one part of the evidence needed before broader browsing.

**What makes it feel like Omarchy.** Reading the active palette alone misses focus, spacing and type scale. Our [appearance model](configuration.md#configuration-model) follows shell defaults, user overrides, fontconfig and Hyprland. The bar uses Omarchy’s own shell. A toolkit choice does not determine the website’s colors.

## Arc workflows

The [research](arc-research.md) describes the user accounts. These decisions apply to the [feature tree](features.md) and [release plan](plan.md#what-ships).

| Workflow | Decision | Reason |
| --- | --- | --- |
| Vertical tabs, hidden chrome and the command palette | Keep in the first release. | Navigation remains available with the rail collapsed. |
| Spaces and profiles | Keep workspaces optional and use Main by default. | Organizing tabs should never require a second login. |
| Pins, Peek and quick URL copy | Adopt **Reset pin**, **Preview link** and **Copy address** for the first release. | Each saves a trip away from the task in an ordinary window. |
| Split view | Use **Open beside** with Hyprland in the first release. Explore restoring a saved pair later. | A saved relationship between tabs is extra work beyond tiling two windows. |
| Little Arc and site routing | Explore separately. Keep ordinary external links as the default. | Some people want a short-lived lookup. Others expect a regular tab. A routing rule can also change the account. |
| Automatic archive | Later, opt-in and reversible. Default off. | Users disagreed about the value of clearing yesterday’s context. History alone does not restore an ordered group of tabs. |

## Round one · product and architecture

The review prompt covered Qt versus GPUI, engine boundaries, direct access to projects, navigation density, site identity, borrowing a document and the private step. Fable reviewed the brief and the proposed design before the plan was finalized. Its prompt preceded the owner's Herdr Desktop clarification. The second round used the revised requirements.

### Fable 5.2 · xhigh

| Critique | Decision and reason |
| --- | --- |
| Zed's compact lists fit the product. GPUI plus CEF makes the application responsible for too much embedding work. | **Originally accepted, toolkit later changed.** Keep tight rows and predictable focus in GPUI. Chromium composition, input, IME and accessibility matter more than the toolkit's visual defaults. Fable described Linux texture import from memory. [CEF's actual callback contract](https://cef-builds.spotifycdn.com/docs/148.0/classCefRenderHandler.html) allows native planes with limited lifetimes. Prove the import path in the first graphics milestone. |
| Remove the engine abstraction. Restrict separation to the product model and views. | **Partly disagree.** Keep a small internal boundary for document identity, revocation, capabilities and lifecycle. Defer interchangeable binary plugins. This preserves the owner's Ladybird and Gecko option without mandating lowest-common-denominator controls. |
| Turn extension and passkey promises into gate tests with named providers and sign-in paths. | **Accept.** Installed packages do not establish parity. Test a blocker, a native-messaging password manager, hardware security keys and phone QR. Keep a working Linux passkey path a daily-use gate. |
| The origin disappears with a hidden rail. Force open the rail during supervision and show a fixed identity indicator. | **Partly accept.** Pin the origin in the expanded rail and retain it along the top when collapsed. Keep ownership and stop controls independent of either panel. A forced-open rail would consume too much of a narrow tile. |
| A timer on copied content promises impossible recall. Send an exact one-shot preview. | **Accept the objection, keep two choices.** “Send once” delivers filtered text. “Lend for 10 min” covers subsequent reads of a changing description within this document. It has a timer and a revoke control. Neither can erase delivered text. |
| Bind accounts to windows so dock changes cannot silently change them. | **Accept.** Display identity and local slot choose where to focus. Each tab keeps its original profile even when the window moves. This follows the installed Omarchy monitor-workspace mapping. |
| Preserve normal browser keys. Spend a leader on agent actions. Alt+digits could number tabs and Alt+↑/↓ could stay with the page. | **Superseded by owner direction.** Use Herdr Desktop's direct mapping above. Keep Alt+←/→ for web history. Give takeover, sharing and disconnect their own chords, with confirmation before ending browser access. The guide distinguishes global shortcuts from focused ones. |
| Make watch inert, show machine identity and give waiting a word as well as a symbol. Identify the site, route and resulting account at hand-off. | **Accept.** The third-party page cannot grant access. Notification opens inspection. Verification and resume are separate, with decline available in both. The chip has shape, count and text. |
| Restrict command and agent results to prefixes. Use the existing Agents surface. | **Partly disagree.** Keep the brief's mixed results, with optional `>` and `@` filters and an explicit Enter action per row. The browser chip opens a scoped list that can be hosted within Omarchy Agents. Keep the existing desktop shortcut. |

### Gemini 4 Neon · xhigh

Requested a first-pass architecture critique of Qt Quick versus GPUI with CEF, Servo, WebKitGTK or wry, modular Chromium/Ladybird/Gecko support, profile confinement, lending, memory and keyboard scope. The first attempt found the Antigravity provider disabled. Enabling it at the owner's request allowed T3 to try a session, which failed before the reviewer could answer. Retrying against the written plan returned “Provider is not authenticated.” The local CLI login and T3 provider profile are separate. No recommendation is attributed to Gemini.

## Round two · first complete HTML set

The second requests targeted the ten screens and guide at `1a2f122`. The questions covered the visual hierarchy, Herdr Desktop chords, T3 navigation and inspector, privacy transitions and whether the layouts change the GPUI decision.

### Fable 5.2 · xhigh

Fable read the pinned screens and inspected desktop renders. Some corrections had already landed between the first set and the report, including different address and command modes and release-to-select. We checked the rendered states again after applying the following changes.

| Critique | Decision and reason |
| --- | --- |
| The longest grant dominated the prompt. The recipient and source account were ambiguous. | **Accept.** Show the local session picker and source account. Give Send once the accent, set initial keyboard focus to Deny, and mark the action Enter will invoke. Keep the wider grant neutral. |
| A browser-drawn 2FA card could be mistaken for the website. Escape silently terminated the run. | **Accept.** Keep the site visible beneath a trusted strip and the approval with the site's authenticator. The mock simulates completion without credentials. Dismiss and Escape leave a pending request accessible from the rail or chip. Explicit decline and a visible five-minute timeout end the browser session. |
| Resuming signed-in reading for an entire run was less constrained than lending a description. A toast disappeared too quickly. | **Reverse the original decision.** Limit resumed access to the earlier of ten minutes and browser-session expiry. Keep the signed-in account on the row and a timer and revoke action in the strip. A site may expose more than a selected region. |
| Origin placement jumped on collapse. Local memory looked like a secure website. | **Accept.** Move site identity to the top of both rail states. Click the host to inspect the selected address, or the magnifier for mixed search. Use a local label for memory and one host spelling for T3. |
| The pause sign rendered as a blue emoji and manual takeover inflated the waiting count. The chip missed other projects. | **Accept.** Draw matched SVG symbols using theme colors, show “You” on takeover and give the global flyout a second project's pending request. |
| Seven large palette rows, redundant switcher previews and mixed typography cost space. | **Accept.** Group and tighten results. Label web search and literal navigation differently. Start on a different recent tab. Give the Ctrl+Tab list a single column with no search field. The later dropdown keeps the account and display and drops the recent-tab preview. Page titles use the system face. Machine identity and authority stay monospace. |
| Agent letters can collide with page access keys. Ctrl+K competes with GitHub. Memory lacked deletion controls. | **Partly accept.** Move lending to Ctrl+Shift+S. Keep Alt+T and Alt+X in supervision, where page input is gated. Demonstrate a GitHub override in the guide. Add reader cycling, keyboard forget, site exclusion and project clearing. |
| Zed's density is a better reference than the initial large all-monospace lists. Drawing this UI offers no special advantage to GPUI. | **Accept the visual advice.** Keep compact styling independent from implementation. The later GPUI choice is about writing the UI in Rust. |

### Gemini 4 Neon · xhigh

The second request asked for an independent critique of the visible permission claims, context panel, switchers and engine choice after the screens existed. T3 rejected it before execution because the provider was unauthenticated. No Gemini output was available for either round.

T3 requires cross-provider reviews through its delegation tool and disallows falling back to the headless CLI. Both Fable critiques used the requested model and effort through that tool. Antigravity was enabled at the owner's request. Its Google consent must be completed in T3 before the missing critiques can be obtained. The comparison above therefore records Fable's views and our decisions only.

## Fable 5.2 design pass · xhigh

Fable edited the ten mockups and [guide](../mockups/index.html) after the move to ordinary Main windows and external CLI clients. The biggest problem was losing the current window context when navigating between screens.

- **Keep the same window.** Carry the theme, optional workspace and CLI state through links. Opening T3 in ordinary browsing should show the session page quietly. The guide resets workspace and connection state. A CLI example can demonstrate access without assigning a project.
- **Keep the host easy to find.** Put New tab beside the address field, emphasize the host and move the full address into tab details. Use sentence case and keep secondary examples under the guide entries they belong to.
- **Accept the extra keyboard hints.** A 180 ms hold on Ctrl reveals tab numbers and rail keys in place. Fast chords stay immediate and the layout stays still.
- **Two follow-ups.** Fable flagged a single command in the ordinary palette and historical links that opened unrelated live sessions. Add Switch workspace to the palette and a direct link to the connected example. Use matching ordinary pages for historical visits. A past reader is useful search context and implies no current connection.

## Questions that remain empirical

| Question | Decision for now | Evidence needed to reopen |
| --- | --- | --- |
| Can GPUI display accelerated Linux frames from CEF? | Require a measured, maintainable path before daily use. | Asahi delivered a [DMA-BUF](phase-2.md#what-we-know). Verify actual import, synchronization, resolution, video and popups on both GPU targets. |
| Can CEF support our daily browsing requirements? | Early tests on the windowless build decide the support list. | Demonstrate a Linux passkey path and named extension workflows including UI, restart and native messaging. |
| Can a confined worker display its page in the main window? | Treat inline watch as a design target. Allow a supervised separate window in early builds. | Native Wayland demo with correct input, isolation, revocation and accessibility under scale changes. |
| Can the visible engine meet the automation requirement? | Use Playwright as the feature benchmark and the actual omasium tab as the test subject. | Failures on required locator, frame, capture, cancellation or scripting tests reopen the embedding choice. |
| Can every agent read return a faithful accessibility tree? | Label partial results. Disable actions without trustworthy element references. | Compare on real forms, live regions, frames and dynamic pages. |
| Can a loan safely follow a changing document? | Bind it to one selected region and stop on ambiguity. Offer one-shot sharing independently. | Prove stale and replaced regions, navigation, delayed replies and expiry cannot widen access. Otherwise ship one-shot only. |
| Should the first release include a second engine? | Keep Chromium first. Use a clean external open for people. | A maintained desktop embedder and passing identity, security and compatibility tests for another engine. |
| Does remote T3 control belong in the first release? | Keep the first release local, with remote project links independent of API access. | Paired device identity, per-session consent, reliable disconnect revocation and an independent architecture review. |

## Validation scope

Checked the standalone HTML structure, internal links, inline scripts and absence of external resources. Rendered desktop and narrow examples, including light mode. Exercised local state changes for grants, takeover, disconnect, hand-off, timeout, revoke, workspace focus, address and command modes, filtering and deletion. The host browser may reserve keys such as Ctrl+Tab or Ctrl+L. These are isolated mockups with simulated data. Native checks cover the shell, engine startup and offscreen rendering on two CPU architectures. Interactive browsing, passkeys and sandbox verification remain open.
