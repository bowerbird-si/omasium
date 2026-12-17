# Omasium External Links, Little Omasium & Site Routing Rules

17 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Decisions](decisions.md) · [Windows & splits](windows.md) · [Native Rust Shield](shield.md) · [Right panel](right-panel.md) · [Memory architecture](memory.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Open design backlog](open-questions.md)

**Goal.** Make external links (`xdg-open` from T3 Code, terminals, Slack, Discord, or mail) predictable and OAuth-safe, provide a **strictly keybind-triggered** floating **Little Omasium** (`omasium --peek`) for fast throwaway lookups on Hyprland without ever hijacking normal link clicks, and offer clean, dry-runnable Lua **Site Routing Rules** that never silently switch accounts.

---

## 1. Core rule: normal links open normally; Little Omasium is keybind-only

Arc's Little Arc frustrated many users because it intercepted *every* external click by default, spawned hidden background tabs behind `Cmd+W`, guessed the wrong Space/profile, and polluted normal history. Omasium draws a hard boundary:

- **100% of ordinary `xdg-open` clicks** open as a **normal tab** in the right existing Omasium window/workspace — **never** Little Omasium by default.
- **Little Omasium (`omasium --peek`) only appears when explicitly summoned via keybind or CLI.**
- **Clean separation from in-window Peek:**
  - **In-window Link Preview (Peek)** (`Shift+Click` inside Omasium, Phase 5) is a lightweight modal card *over* the current tab (`Esc` returns to your cursor/draft, `Keep as tab` or `Open in split` promotes).
  - **Little Omasium (`app_id = omasium-peek`)** is an OS-level floating Hyprland window summoned from *outside* Omasium (Ghostty, Neovim, T3 Code, Slack) for a quick lookup without leaving your current Hyprland workspace.

---

## 2. Keybind-only Little Omasium (`omasium --peek`)

### 2.1 Omarchy / Hyprland triggers (zero binding collisions)
Designed directly against Omarchy's default Hyprland bindings (`Super+Shift+B` = Browser, `Super+Shift+Alt+B` = Private Browser, `Super+Shift+O` = Obsidian, `Super+O` = Pop window):

| Keybind (Omarchy default) | Command | Result |
| --- | --- | --- |
| **`Super+Alt+B`** | `omasium --peek` | Opens centered floating `omasium-peek` (`960 × 680`) on your **current monitor & Hyprland workspace**, focused directly in the address/search input for a fast lookup. |
| **`Super+Ctrl+B`** | `omasium --peek --clipboard` | Opens the URL currently in clipboard/selection directly in Little Omasium (falls back to empty lookup if clipboard is not a URL). |

### 2.2 Hyprland 0.57+ window class & warm IPC launch
- **Dedicated Wayland `app_id = omasium-peek`:** Keeps Little Omasium cleanly distinct from tiled `omasium` windows. Ships one Omarchy Hyprland rule (`float = true`, `center = true`, `size = { 960, 680 }`) so it floats cleanly above tiled terminals/editors and honors Omarchy's cross-monitor centering (`pop.lua`).
- **Warm `< 80 ms` spawn, ~15 MiB overhead:** `omasium --peek` sends a typed IPC command over Omasium's local Unix socket to open a floating GPUI window backed by the **single shared human `omasium-cef` host** ([windows.md](windows.md#process-and-memory-topology)) — never starting a second Chromium process tree.

### 2.3 Single-page UX (fixing every Little Arc annoyance)
```text
┌─────────────────────────────────────────────────────────────────────┐
│ 🔒 docs.rs/gpui/latest/gpui/      [Main ▾]  [Promote ↗ ^O]    [×]  │
├─────────────────────────────────────────────────────────────────────┤
│                                                                     │
│                     floating quick-lookup page                      │
│                (no rail, no hidden tabs, Ctrl+W closes)             │
│                                                                     │
└─────────────────────────────────────────────────────────────────────┘
```

- **Zero hidden tabs:** Strictly single-page with normal Back/Forward history. Links with `target="_blank"` navigate cleanly in place (with an optional Promote action) — never creating invisible background tabs that trap close shortcuts.
- **Zero-reload Promote (`Ctrl+O`):** Moves the **live `CefBrowser` zero-reload** straight into the matching full Omasium window/workspace (honoring Site Routing Rules or your last active workspace, preserving scroll position, video playback, and form drafts), closes `omasium-peek`, and focuses the target window.
- **Predictable dismissal (`Ctrl+W` & smart `Esc`):**
  - `Ctrl+W` always closes Little Omasium immediately and returns Hyprland focus cleanly to the underlying app.
  - `Esc` follows `peek.esc_closes = "when_clean"` by default: closes immediately when focus is not inside an active text input or unsaved form draft (and requires a second `Esc` if a draft is active, preventing accidental dismissal mid-query). Configurable to `"always"` or `"never"`.
- **Ephemeral history by default (`peek.ephemeral_history = true`):** Throwaway lookups stay out of your 30-day `Visited` FTS5 history unless you **Promote** (`Ctrl+O`) or explicitly Save (`Ctrl+D`).
- **Explicit profile switcher:** Defaults to `Main` (or matched routing rule's profile when opened with a URL), with a 1-click `[Main | Studio | Private]` switcher in the slim 30 px header.

---

## 3. External link (`xdg-open`) pipeline & OAuth Callback Guard

Every external link click from T3 Code, Ghostty, Slack, Discord, or mail runs through a deterministic four-stage pipeline in Rust before touching a window:

```text
xdg-open <url>
  │
  ├─ 1. Shield URL Hygiene & Bounce Unwrap (docs/shield.md)
  │       • Strips tracking params (utm_*, fbclid…) & unwraps redirect wrappers
  │         (Slack/Outlook safelinks, l.facebook.com, out.reddit.com) BEFORE rule matching.
  │
  ├─ 2. Built-in OAuth / SSO Callback Guard (oauth_guard = true, runs BEFORE user rules)
  │       • Detects localhost/127.0.0.1 callbacks (/callback, /oauth*, /auth/callback),
  │         /authorize, /login/device, or redirect_uri=http://localhost.
  │       • NEVER misroutes an auth handshake to a different profile or Little Omasium.
  │       • Routes to the active human profile (or pops a 1-key Account Picker if multiple
  │         profiles like Main + Studio are open and the auth host is ambiguous).
  │
  ├─ 3. Declarative Lua Site Routing Rules (Section 4 · first match wins)
  │       • Matches unwrapped host, path prefix/glob, optional source_app, scheme.
  │
  └─ 4. Destination, Deduplication & Hyprland Focus
          • Exact-URL reuse (reuse_existing_tab = true): focuses existing identical tab
            instead of spawning duplicates (never clobbering a tab with an unsaved draft).
          • Default fallback (no rule): opens a normal tab in the most recently focused
            non-private human window (never hijacking Private windows or watched CLI tabs).
          • Hyprland focus: "activate" (default via xdg_activation_v1) or "background"
            (opens silently with a quiet Omarchy toast, e.g. "Opened in shell").
```

---

## 4. Declarative Lua Site Routing Rules ("Air Traffic Control" done right)

Omasium fixes the three core failures of Arc's Air Traffic Control (buried GUI setup, broken wrapped redirects, and silent cross-profile jumps):

- **First-match-wins Lua rules (`routing.rules`):**
  - **Matchers:** `host` (exact or wildcard glob, e.g. `*.figma.com`), `path` (prefix/glob, e.g. `/ginger/*` so `github.com/ginger/*` routes to `ginger`/`Studio` while `github.com/*` stays on `Main`), optional `source_app` (active Hyprland caller window class at click time, e.g. `"slack"`, `"t3-code"`, `"ghostty"`), and `scheme`.
  - **Targets:** `workspace` (`"ginger"`, `"shell"`, or `"active"` for the currently active workspace), optional explicit `profile` override, and optional per-rule `focus = "activate" | "background"`.
- **1-click rule creation from the current page:**
  - In the Right Panel **`About`** tab or **`Ctrl+K` (`> Always open this site in…`)**, bind the current host or path prefix (`github.com/ginger/*`) to the active workspace in one click.
  - Persists to `~/.config/omasium/routing.toml` (evaluated below explicit `config.lua` precedence per [configuration.md](configuration.md#configuration-model)); if `config.lua` already defines `routing.rules`, offers a 1-click copyable Lua snippet instead of clobbering user Lua.
- **Zero silent account switches:**
  - When a rule routes to a workspace using another profile (e.g., `Main` → `Studio`), Omasium displays a brief, non-blocking 2 s toast: `Routed to ginger · Studio  [Move to Main]`.
  - For **unmatched** external links when multiple profiles (`Main` + `Studio`) are open simultaneously, `routing.on_ambiguous` controls behavior:
    - `"last_active"` *(default — zero friction on single-profile `Main` setups)*
    - `"ask"` *(pops a fast, centered 1-key GPUI destination picker: `1: shell (Main) · 2: ginger (Studio) · P: Peek` so work and personal links never silently mix)*.
- **Non-hijacking internal navigation (`routing.apply_to_internal`):**
  - Defaults to `"hint"` (or `false`): typing a URL in `Ctrl+T` / `Ctrl+K` stays in your current window and never yanks focus away unexpectedly; `"hint"` simply surfaces a quiet secondary `→ ginger (Studio)` badge in `Ctrl+K`.

---

## 5. CLI & Lua configuration

Every routing rule and peek action is inspectable, dry-runnable, and scriptable through the shared Rust action catalog ([cli.md](cli.md)):

```sh
# Launch Little Omasium on demand (never triggered automatically by xdg-open)
omasium --peek [url] [--profile Main|Studio|Private]
omasium --peek --clipboard

# Open external URLs explicitly with focus or profile control
omasium open https://github.com/omarchy/shell/pull/482 --background

# Dry-run & manage site routing rules (owner-authorized)
omasium route test "https://l.facebook.com/l.php?u=https%3A%2F%2Fgithub.com%2Fginger%2Fapi%2Fpull%2F42" --from slack --json
omasium route list --json
omasium route add --host github.com --path "/ginger/*" --workspace ginger
omasium route remove <rule-id>
```

```lua
-- ~/.config/omasium/config.lua
return {
  peek = {
    enabled = true,                 -- strictly keybind/CLI-only; never default for xdg-open
    size = { 960, 680 },            -- floating Hyprland geometry for app_id = omasium-peek
    ephemeral_history = true,       -- keep throwaway lookups out of Visited unless promoted (Ctrl+O)
    esc_closes = "when_clean",      -- "when_clean" | "always" | "never" (Ctrl+W always closes)
  },
  external_links = {
    default_target = "last_active", -- normal tab in most recent non-private human window
    focus = "activate",             -- "activate" | "background"
    reuse_existing_tab = true,      -- focus identical open URL instead of duplicating
    oauth_guard = true,             -- never misroute localhost/OAuth/SSO callbacks
  },
  routing = {
    on_ambiguous = "last_active",   -- "last_active" | "ask" (1-key chooser for multi-profile setups)
    apply_to_internal = "hint",     -- false | "hint" (never hijacks Ctrl+T)
    rules = {
      { host = "github.com", path = "/ginger/*", workspace = "ginger" }, -- inherits Studio
      { host = "linear.app", path = "/ginger-media/*", workspace = "ginger" },
      { host = "localhost", workspace = "active" },                      -- stays in active dev workspace
      { source_app = "slack", host = "*.figma.com", workspace = "ginger", focus = "activate" },
    },
  },
}
```

---

## 6. Verification & phased rollout

| Phase | Deliverable & verification gate |
| --- | --- |
| **Phase 6 · Omarchy desktop** | Ship dedicated `app_id = omasium-peek` floating Hyprland rule, Omarchy keybinds (`Super+Alt+B`, `Super+Ctrl+B`), warm `< 80 ms` IPC spawn on the shared human `omasium-cef` host, single-page discipline, zero-reload `Ctrl+O` Promote, smart `Esc`/`Ctrl+W`, `ephemeral_history = true`, and the 4-stage `xdg-open` pipeline (Shield unwrap + OAuth Callback Guard + tab reuse + `activate`/`background` Hyprland focus). Verify zero accidental Little Omasium popups on normal `xdg-open` clicks. |
| **Phase 7 · Workspaces & accounts** | Ship first-match Lua `routing.rules` (`host`, `path`, `source_app`, `scheme`), `omasium route test|list|add|remove`, 1-click `About`/`Ctrl+K` rule creation (`routing.toml` below `config.lua`), non-hijacking `Ctrl+K` hints, 2 s undoable cross-profile route toast, and `on_ambiguous = "ask"` multi-profile chooser. Verify wrapped Slack/Outlook links unwrap before matching and OAuth callbacks (`gh auth login`, `linear auth login`, `localhost` PKCE) never fail across `Main`/`Studio`. |
