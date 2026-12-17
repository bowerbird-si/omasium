# omasium feature tree

[Product plan](plan.md) · [Implementation plan](implementation.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Arc research](arc-research.md) · [Decisions](decisions.md) · [Offline mockups](../mockups/index.html)

omasium opens straight into a browser window using **Main**. You can keep using it that way indefinitely. Workspaces organize tabs, projects add context, and profiles decide which sites share a login. External agents can request browser access through the CLI.

This is a product specification. The first release is the design target. **Optional** features require a user choice, **Gated** features require compatibility or isolation tests, and **Later** items sit outside the first release. The HTML examples illustrate selected flows. The [native prototype](../README.md#run-the-window) supports a Chromium journal and form, local history navigation, reload and two native diagnostic pages. Public browsing and the automation CLI are pending.

## 1. Everyday browsing

- [Main window](../mockups/main.html)
  - Start with a page and a collapsible vertical rail. No setup, project picker or agent controls on first launch.
  - Keep the current site visible when the rail collapses. Show the full address on demand.
  - Show tab titles and muted icons. Hold Ctrl to reveal tab numbers and rail shortcuts in place of icons. Quick chords work immediately.
  - Open [tab details](../mockups/main.html?panel) on the right to inspect the page, profile and any workspace association.
- Pages and tabs
  - Open, close, switch, navigate back and forward, reload and find text on the page.
  - Download files, open private windows and restore ordinary tabs after restart.
  - **Proposed daily-use basics** — bookmark management and HTML import/export, page zoom, print, PDF viewing, per-tab audio controls, site permissions, clearing browsing data, page source and owner developer tools.
  - Detach a tab into a real Hyprland window. Keep its profile and workspace.
  - Open a clean URL in another browser by explicit choice.
- Pins and previews
  - Pin any human tab in a plain window or a workspace. Store its home URL separately from its current location. Switching tabs preserves the current page. **Reset pin** returns to the saved URL.
  - **Preview link** opens a temporary view with its own visible origin. Escape returns to the draft, scroll position and keyboard focus. **Keep as tab** retains the page in the same profile.
  - Keep ordinary tabs until closed. Automatic archiving is off by default.
- [Recent tabs](../mockups/switcher.html)
  - Tap Ctrl+Tab to return to the last tab. Hold Ctrl to cycle a stable list and release to select.
  - Use Ctrl+PageUp or Ctrl+PageDown for rail order. CLI tabs never change human tab numbers.

## 2. Search and keyboard control

- [One palette](../mockups/palette.html)
  - `Ctrl+L` edits/navigates the current tab URL. **`Ctrl+T`** opens the floating Command Palette in **new-tab mode** (type a URL, search the web, or pick from visited history, bookmarks, reading list, and open tabs to open in a new tab; `Esc` cancels with zero stray empty tab). `Ctrl+K` opens the same palette for mixed switching, navigation, history, and commands.
  - `Ctrl+Shift+P` or `>` narrows to commands. `@` finds [connected clients and their tabs](../mockups/palette.html?connected).
  - Show real site **favicons** across the palette, left rail, switcher, and archive, **preserving each favicon's original silhouette and curves** (never forcing every favicon into a uniform circular/squircle clipping mask or artificial tile frame).
  - Label the Enter action on every result. Distinguish navigation from web search and keep destructive actions out of the default selection.
  - Keep local suggestions on the device.
  - **`Ctrl+H` / `Ctrl+J` Archive** opens as a **full-page native GPUI view** in the main content area (centered calm column on the canvas background, leaving the 30 px top bar and left rail intact — never a cramped pop-up modal).
- [Direct shortcuts](../mockups/keys.html)
  - Ctrl+1–9 selects a tab. Alt+1–9 selects a configured workspace. Super+1–9 stays with Hyprland.
  - Ctrl+Shift+B toggles the rail. Ctrl+Shift+. toggles details. Ctrl+Shift+O detaches the tab.
  - **Copy address** copies the current URL in one chord, even with the rail hidden. Keep focus in the page.
  - Ctrl+? opens the shortcut guide. Support remapping, keyboard layouts, IME input and per-site passthrough.
  - Use single chords. Leave Ctrl+Space available to the page and input method.

## 3. Workspaces and projects · Optional

- Browser workspaces
  - Group tabs and pins without selecting a repo, account or desktop workspace.
  - Click the workspace name or press Ctrl+Shift+J for the [workspace dropdown](../mockups/workspaces.html). Check the profile and shortcut on each row.
  - Move with arrows or a first letter to see the account and any mapped desktop destination. Press Enter to switch or Esc to cancel.
  - Keep ordinary windows available alongside named workspaces.
- Project links
  - Link a workspace to a Git repository, T3 project or development machine when useful.
  - Pin pull requests, issues, docs, deployments and staging pages alongside ordinary tabs.
  - Remove the link without losing tabs, logins or history.
- Hyprland mapping
  - Optionally associate a browser workspace with a display and desktop slot.
  - Focus an existing window or use the mapping on explicit launch. Switching desktops alone never creates a window.
  - Keep the same profile through window moves, docking and workspace renumbering.
- **Later** — suggested pins, worktree discovery and reusable workspace templates.

## 4. Profiles and accounts

- **Main by default**
  - Ordinary windows, new workspaces and linked projects use Main unless explicitly assigned another profile.
  - Windows using Main share cookies and site logins. A project link alone creates no account separation.
- **Optional** profile assignment
  - [Assign a profile](../mockups/main.html?workspace=shell&panel) to a project. Choose an existing profile or create one. Multiple projects can use the same profile.
  - Preview the destination profile before opening. A separate profile has its own site data and sign-ins.
  - Changing the assignment applies to new tabs. Keep existing tabs in their original profile unless the user chooses to reopen them.
  - Choose Main again to remove the override. Retain the other profile and its data.
- Separate modes
  - Private browsing stays outside regular history and session restore.
  - Every external CLI session starts in an empty, isolated browser profile, even when working on a project that uses Main.

| Example | Project link | Human profile | Result |
| --- | --- | --- | --- |
| Ordinary window | None | Main | Browse immediately. |
| Reading workspace | None | Main | Separate tab list, same sign-ins. |
| shell workspace | Git repo | Main | Project pins, same sign-ins. |
| ginger workspace | T3 project | Studio, explicitly assigned | Separate client account. |

## 5. Omarchy desktop

- Appearance
  - Follow the active Omarchy theme, shell control states, spacing, text size, font, corner rounding and light or dark mode live.
  - Use Gruvbox dark in the mockups. Keep site colors independent of browser chrome.
- Window management
  - **Open beside** puts a second page in a real window. Hyprland handles placement, splits, focus and detached windows.
  - Find eligible tabs from the desktop launcher. Exclude private and sensitive tabs.
  - Expose global shortcuts in Which Key and keep bindings in one user-owned Lua file.
- [Bar and notifications](../mockups/bar.html)
  - Hide the browser chip when idle. Show working ▸, waiting ⏸ and problem ● with counts and text.
  - Inspect connections across windows and jump to a request. Dismissing a notification leaves it pending.
  - Hide sensitive details when locked.
- **Later** — individual tabs in the desktop overview with privacy-aware previews.

## 6. Command line and external control

- [Full CLI design](cli.md)
  - Make every browser action discoverable and callable by an authorized user. This includes tabs, windows, pins, previews, profiles, workspace mappings, history, downloads, settings and desktop actions. Human decisions return a pending request.
  - Use direct verbs for frequent tasks. Discover the rest with `omasium commands`, `describe` and `capabilities`. Invoke any registered action by ID with `omasium call`.
  - Run multi-step Lua workflows with `omasium run`. Compose commands with JSON, stream events as JSON Lines and keep a local client connected over stdio.
- Page automation
  - Target tabs, frames, popups and dialogs by stable handles. Use semantic locators, snapshot references, selectors or pointer coordinates.
  - Support the full range of page input, condition-based waits, assertions, timeouts and cancellation. Arm event listeners before actions.
  - Read page content and accessibility data. Capture screenshots and PDFs, inspect console errors and manage approved file transfers.
  - **Gated** — custom page JavaScript and advanced diagnostics in explicitly authorized, isolated development profiles. Check engine support against [Playwright workflows](cli.md#playwright-as-the-benchmark).
  - **Later** — recording and replay, network fixtures, tracing, media capture, clock and device emulation.

### External agents · Optional, gated on isolation

- Client integration
  - Agents stay in T3, a terminal, Codex Desktop or another client. That client owns the conversation, task and process.
  - Use **`omasium`** for the browser and its CLI. Running it alone opens the browser. Commands that access a live browser use an approved local session.
  - Offer an external MCP adapter over the same commands and permissions.
- Common commands
  - `omasium tabs` — list the caller's tabs and active loans.
  - `omasium open <url>` — request an isolated tab for an approved site.
  - `omasium read <tab>` — return readable Markdown and available accessibility information.
  - `omasium click <tab> <target>` and `omasium fill <tab> <target> …` — request one precisely scoped interaction.
  - `omasium history <query>` — search only the separately approved slice of local history.
- Session permissions
  - Identify the client, machine, session and requested site. Show workspace context when present.
  - Start with look-only access. Ask before a new site or action. An explicitly approved workflow can cover repeated actions within its scope and duration.
  - An ordinary client has no access to human profiles, other sessions, arbitrary scripts or device controls. Authorize owner and development workflows separately.
  - Report approval required, paused, denied and disconnected states to the caller. Never replay a pending action on resume.
- **Later** — paired remote clients and richer page extraction.

## 7. Sharing and human control

- [Watch a CLI tab](../mockups/agent.html)
  - Label tabs by external caller. Show the site, access level and recent requests in the inspector.
  - Watch without sending page input. Take over to suspend commands, then explicitly hand control back.
  - Disconnect to revoke that session's grants and close its isolated tabs. The external agent and human tabs keep running.
- [Lend this tab](../mockups/permission.html)
  - Choose a recipient and preview exactly which text they will receive. Redaction is best effort.
  - Send once for a snapshot, or lend the selected region for up to ten minutes of fresh reads.
  - End the loan on revoke, expiry, navigation or loss of the selected region. Previously shared text cannot be recalled.
- [Private hand-off](../mockups/handoff.html)
  - Pause browser access for a captcha, payment, passkey or two-factor challenge.
  - Inspect the requester and destination. Complete the private step directly on the site or decline.
  - Require a separate resume decision. Show the resulting account, duration and revoke control.
  - Decline after five minutes without a decision. Limit resumed signed-in reads to ten minutes or session end, whichever comes first.

## 8. Local history and memory

- [Find a visit](../mockups/history.html)
  - Search titles, cleaned URLs and opt-in excerpts locally. Filter by site, time, reader and optional workspace.
  - Show who visited a page and when. Distinguish human visits from approved CLI activity.
  - Keep ordinary browsing searchable without a project. Sharing a profile never expands a client's history grant.
- Control retention
  - Keep 30 days by default. Omit private visits, form values, loans and private challenges.
  - Forget a visit, exclude a site or clear the selected scope, including search suggestions.
  - Keep CLI history access off until the user selects its scope and duration.
- **Later** — explicit searches across workspaces, longer retention by choice and optional on-device semantic search.

## 9. Compatibility and accessibility

- First target
  - Share a [Rust core](plan.md#rust-first) across the UI, CLI and Lua actions. Keep the engine interface independent of the toolkit.
  - Build the UI in GPUI. Start with Chromium through CEF and prove accelerated Wayland composition, input, scaling and keyboard navigation. See the [toolkit comparison](plan.md#qt-quick-versus-gpui).
  - Test screen-reader focus across the rail, page, dialogs and inspector.
  - Support x86_64 and aarch64 after testing on real Asahi hardware with 16 KiB pages.
- **Gated** capabilities
  - Verify extensions, password-manager integration, passkeys and hardware keys against named workflows.
  - Test PDF, media, WebGL and screen sharing. Publish the combinations that work.
  - Require worker isolation and revocation tests before enabling external access.
- **Later** experiments
  - Evaluate Ladybird and Firefox/Gecko behind the engine boundary if viable desktop embedding becomes available.
  - Revisit Servo as a Rust engine when site compatibility and the embedding contract meet the release tests.

## 10. Lua configuration

- [User configuration and example](configuration.md)
  - Start with sensible defaults and no setup. Customize the browser in `~/.config/omasium/config.lua` or the XDG equivalent.
  - Configure appearance, search, restore behavior, workspaces, profile assignments, pins, keyboard shortcuts, site overrides, history and automation preferences.
  - Define named commands once for the CLI, palette and keyboard guide. Export labelled global bindings to the opt-in Hyprland integration.
  - Inspect, validate and reload with `omasium config`. Preserve the previous settings if a reload fails.
  - Keep live grants and sign-in state out of configuration. Never load project Lua automatically.

## 11. Later and exploratory work

The [Arc research notes](arc-research.md) explain the user workflows. The [decision record](decisions.md#arc-workflows) distinguishes the first release from later ideas.

- **Later, optional** — restore selected tabs as an ordered group. Offer automatic archiving only by explicit opt-in, with a choice of idle interval and a way to undo it. Exclude pins, drafts and active tasks.
- **Explore** — a temporary floating window for links from other apps, with an action to keep the page.
- **Explore** — save and restore two pages as a Hyprland pair. Ordinary side-by-side opening is part of the first release.
- **Explore** — explicit site-to-workspace rules for external links. Preview the profile when the destination is ambiguous.

## Outside the product

No built-in agent runtime, AI chat, sync service, password vault or news feed. The browser manages browsing and access. External tools own agent execution.
