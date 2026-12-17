# Omasium Right Panel, Notes, Saved Bookmarks and Spatial Chrome

17 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Organization & folders](organization.md) · [Reader & Reading List](reader.md) · [Windows & splits](windows.md) · [Sync](sync.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Decisions](decisions.md) · [Right panel mockup](../mockups/right-panel.html)

**Goal.** Give Omasium a T3 Code-style collapsible **Right Panel** (`About · Note · Read · Saved · Agent` + `⤢ Maximize`) paired with **pixel-stable top-edge chrome** so the left rail toggle (`◧`) always lives top-left, the right panel toggle (`◨•`) always lives **on the right side** at top-right, and collapsing either panel never teleports buttons or shifts the page vertically.

---

## 1. Spatial permanence: unified 30 px top chrome bar

Earlier mockups placed collapse buttons (`◧` and `◨`) at the bottom-left of the vertical rail and moved them to a `.peek` strip at the top when folded. That caused two UX failures: clicking `◧` teleported the toggle across the screen, and the right panel could not be triggered from the right side when the left rail was open.

Omasium resolves both with one **quiet 30 px top bar** spanning the browser window (the same spatial model as T3 Code):

```text
Expanded left rail, Right panel CLOSED (Vivaldi-style top-of-rail workspace header — default):
┌─────────────────────────────────────────────────────────────────────────┐
│ ◧             🔒 github.com/omarchy/shell/pull/482        ⌕         ◨• │
├────────────────┬────────────────────────────────────────────────────────┤
│ ◈ shell ▾    3 │                                                        │
│ ────────────── │                                                        │
│ ▾ Sprint 14    │                         page                           │
│   #482 hotplug │                                                        │
│ ────────────── │                                                        │
│ open tabs      │                                                        │
│       +        │                                                        │
│                │                                                        │
│ ◷  ▦           │                                                        │
└────────────────┴────────────────────────────────────────────────────────┘

Collapsed left rail (click ◧ or Ctrl+Shift+B — 0 px button jump, 0 px vertical shift):
┌─────────────────────────────────────────────────────────────────────────┐
│ ◧  shell ▾    🔒 github.com/omarchy/shell/pull/482        ⌕         ◨• │
├─────────────────────────────────────────────────────────────────────────┤
│                                  page                                   │
└─────────────────────────────────────────────────────────────────────────┘

Right panel OPEN (click ◨• on the RIGHT or Ctrl+Alt+B / Ctrl+Shift+.):
┌─────────────────────────────────────────────────────────────────────────┐
│ ◧             🔒 github.com/omarchy/shell/pull/482        ⌕         ◨• │
├────────────────┬──────────────────────────────────┬─────────────────────┤
│ ◈ shell ▾    3 │                                  │ About Note Read Sv ⤢│
│ ────────────── │                                  │ ─────────────────── │
│ ▾ Sprint 14    │               page               │ (active surface)    │
│   #482 hotplug │                                  │                     │
│ ────────────── │                                  │                     │
│ open tabs      │                                  │                     │
│       +        │                                  │                     │
│ ◷  ▦           │                                  │                     │
└────────────────┴──────────────────────────────────┴─────────────────────┘
```

### Spatial invariants
- **Left-rail toggle (`◧` · `Ctrl+Shift+B`):** Stays at the exact same top-left pixel coordinates whether expanded or folded (**0 px cursor travel**).
- **Vivaldi-style Workspace Switcher (`◈ shell ▾  3` · `Ctrl+Shift+J`):** Lives by default at the **top of the left rail** (`rail.workspace_switcher = "rail_top"` — directly scoping the pins, folders, and tabs below it and keeping the 30 px top bar symmetrically balanced). Clicking opens a Vivaldi-style workspace dropdown showing each workspace's icon, name, open-tab count, profile/account subtitle, `Alt 1–9` shortcut, and `+ New workspace`. When the left rail is folded, a quiet `shell ▾` chip remains reachable beside `◧`. Configurable in `config.lua`: `rail.workspace_switcher = "rail_top" | "topbar" | "rail_bottom"`.
- **New tab (`+` · `Ctrl+T`):** A quiet centered `+` button directly underneath the last open tab inside the vertical left rail (Vivaldi style — no label clutter, right where the new tab appears; always reachable via `Ctrl+T` when folded).
- **Right cluster (`◨•` · `Ctrl+Alt+B` / `Ctrl+Shift+.`):** Always pinned alone at **top-right on the right side**, directly above where the right panel opens, with zero unrelated actions beside it. A single quiet accent dot (`•`) appears on `◨` whenever the active page has a saved note; the panel never auto-opens.
- **Zero vertical page jump:** Folding or unfolding the left rail never inserts or removes a `.peek` strip above the viewport — the top bar stays fixed at 30 px, and site identity (`🔒 host/path`) never moves or disappears.
- **Zero horizontal right chrome when closed:** No permanent ~40 px right vertical icon rail stealing width on narrow Hyprland tiles (`panel closed = 0 px`).
- **Clean bottom-left footer:** The bottom of the left rail holds only quiet workspace tools: **`◷` Archive (`Ctrl+H`)** and **`▦` Tab Overview (`Ctrl+Shift+A`)** — never sidebar collapse controls.
- **Fullscreen & optional zen mode:** Fullscreen (`F11`) hides the 30 px top bar cleanly (revealing on `Ctrl+L` or top edge intent). `chrome.topbar = "always"` is the default; `"auto"` is available in Lua for distraction-free setups.

---

## 2. Right Panel architecture (Option B · T3 Code `RightPanelTabs` + Maximize)

The right panel is a single resizable container (**default `300 px`, resizable `280–520 px`**; optionally widens cleanly to `~380–420 px` for `Agent` terminal sessions) that shows **one active surface at a time** via a compact header (`About · Note · Read · Saved · Agent`) plus **`⤢ Maximize / Restore` (`Ctrl+Alt+E`)** and **`×` Close**.

- **Open state is per window; content follows focus.** Switching tabs (`Ctrl+Tab`) or clicking between panes in a 2-pane split never opens/closes the panel or reflows the page — `About` and `Note` rebind smoothly to the focused tab or pane, while an active `Agent` session pins to its launch target by default so mid-turn tab switches never derail a running agent.
- **Instant Maximize / Restore (`Ctrl+Alt+E` or `⤢`):** Expands the active right-panel surface across the full content width beside the left rail, then restores cleanly back to drawer width. This lets the exact same surface serve side-by-side glances, full-width bookmark/reading triage, split Markdown writing, and wide terminal agent sessions without duplicating screens.
- **Configurable tab order in Lua:** Defaults to `{"about", "note", "read", "saved", "agent"}`; users can reorder or trim `panel.tabs` in `config.lua`.

### The five Right Panel tabs

| Tab | Role | Side-by-side (300–400 px) | Maximized (`Ctrl+Alt+E`) |
| --- | --- | --- | --- |
| **`About`** | Context-shaped inspector (auto-adapts; no manual sub-tabs) | Shows **Tab Details** (canonical URL, profile, workspace, `Ctrl+D` Save, sharing) on normal tabs; **Reader Outline (TOC)** first in Reader Mode; **CLI Watch** (caller, grants, request log) first on supervised tabs. | Wide inspector with full request log & metadata. |
| **`Note`** | Owner-only Markdown notes (`Page · Workspace` toggle) | Plain `.md` editor bound to the active page's cleaned canonical URL (or pinned item ID) or the active workspace scratchpad, plus `Open in $EDITOR`. | Split-view **Markdown editor + live formatted preview** without leaving Omasium. |
| **`Read`** | Local `.md` Reading List queue ([reader.md](reader.md)) | Quick unread queue with word counts & read times; click any article to open in native GPUI Reader Mode. | Full-width filterable grid of saved `.md` articles with summaries & bulk archive. |
| **`Saved`** | Flat searchable bookmarks archive | Quick search & open saved links with flattened path chips (`dev/wayland`, `rust/gpui`) + `Pin to rail` for depth ≤ 2 clusters. | Full-width bookmark manager with tag/path filter, HTML import/export & cleanup. |
| **`Agent`** | Embedded Omarchy default agent CLI (`omarchy agent --inline`) | Native GPUI PTY running the user's configured Omarchy default agent (`omarchy-default-agent`), automatically scoped to the open page, active workspace, and linked project folder (`cwd` when linked). Zero mode toggles; lazy-spawned (0 MiB RAM until opened). | Full-width coding-agent terminal inside Omasium, plus 1-click pop-out to Hyprland. |

---

## 2.5 Embedded Omarchy Default Agent (`Agent` tab)

Rather than building a custom LLM chat UI or managing API keys inside Omasium, the `Agent` tab hosts a clean, full-height GPUI PTY running **Omarchy's own `omarchy agent --inline`** (which reads `~/.config/omarchy/defaults/agent` via `omarchy-default-agent` — supporting `claude`, `codex`, `agy`, `opencode`, `pi`/`local`, `grok`, `cursor-agent`, etc., plus Omarchy's multi-account dispatch and model defaults). If no default agent is configured yet, the tab shows one button (`Choose default agent`) that opens `omarchy-shell omarchy.agents open`.

### Single unified context (minimal coding-agent CLI)

There are no scope toggles, chat chrome, or prompt templates — the `Agent` tab is **just a minimal GPUI terminal running `omarchy agent --inline`**, automatically scoped in one unified way:

- **Always includes the open page + workspace + linked project folder:** Spawns with `cwd` in the active workspace's linked project folder (e.g. `~/Projects/omarchy-shell`, falling back to `~/Work` when unlinked) and injects `OMASIUM_SOCKET`, `OMASIUM_SESSION_TOKEN`, `OMASIUM_TAB_ID` (active page), `OMASIUM_WORKSPACE`, and `OMASIUM_PROJECT_DIR` so the coding agent always has live access to the open page (`omasium read`), active workspace (`organize`), and linked project files in one plain CLI session.

### Guardrails & ergonomics
- **Zero idle overhead:** No PTY or agent process starts until the user opens the `Agent` tab (or presses `Ctrl+Alt+A`).
- **Broker authority overrides harness auto-approve:** Because `omarchy agent --inline` runs harnesses unattended (`--permission-mode auto` / `--approve-for-me`), Omasium enforces safety boundaries **inside Omasium's Rust CLI broker** on every request. Private windows, cookies, other profiles, and owner-only `notes/` stay strictly blocked (unless the user explicitly clicks *Attach page note* as a one-shot send).
- **Launch-tab stability:** The injected `OMASIUM_TAB_ID` tracks the focused tab cleanly via `omasium` metadata while never interrupting an in-flight read; 2FA / private steps automatically suspend `OMASIUM_SESSION_TOKEN` until the human resumes.
- **Seamless pop-out:** Click `Pop out ↗` to hand the session (`--continue` / `--session`) off to a Hyprland-tiled terminal window if a quick question turns into a long coding session.

---

## 3. Notes: the 7th primitive (owner-only Markdown)

Notes extend the six primitives in [organization.md](organization.md) as a clean seventh, owner-only primitive:

- **Storage format:** Plain UTF-8 Markdown files in configurable `notes.dir` (default `~/.local/share/omasium/notes/` or user-pointed `~/Notes/omasium/`), indexed in SQLite FTS5 and eligible for local-first [multi-device sync](sync.md) (never synced as live browser cookies).
- **Two-way scope (`Page · Workspace`):**
  - **Page notes** key on the **cleaned canonical URL** (using the history cleaner's canonicalization rules — stripping tracking query params and fragments so SPA/UTM noise never orphans a note). If the tab is a Pin or Pinned Folder item, the note binds to the **pin ID** so drifting away from the home URL keeps the pin's note attached.
  - **Workspace notes** bind one scratchpad `.md` file per workspace (e.g., `notes/ws-shell.md`).
- **Capture without opening the panel:** `> Add selection to note` (palette, context menu, or CLI) appends the selected DOM-to-Markdown quote + source citation directly to the page's `.md` note even while the right panel is closed, lighting up the subtle `•` dot on `◨`.
- **Escape hatch to `$EDITOR`:** Clicking `Open in $EDITOR` opens the underlying `.md` file in the user's configured editor, which Hyprland tiles beside Omasium; external disk edits reload cleanly.
- **Strict privacy boundary (owner-only):**
  - Notes are **never** readable by `omasium read`, tab loans (`Lend this tab`), or the external-agent `organize` grant.
  - Taking a note while inside a Private window displays an explicit prompt before writing to disk (matching the Reading List privacy rule in [reader.md](reader.md)).

---

## 4. Unified Archive (`Ctrl+H`) alongside the Right Panel

Memory (`Ctrl+H`) becomes the unified full-width **Archive** with five scopes:

`Visited` · `Reading list` · `Saved` · `Notes` · `Downloads`

- `Ctrl+H` opens Archive at `Visited` (30-day FTS5 browsing memory); `Ctrl+J` jumps straight to `Downloads` ([downloads-media.md](downloads-media.md#12-unified-archive-ctrlj--safety-invariants)).
- `Ctrl+Shift+L` opens the Reading List (`Read` tab in the right panel, or maximized via `Ctrl+Alt+E`, configurable to open Archive's `Reading list` scope).
- `Ctrl+D` saves/unsaves the current page to `Saved` (flat bookmark entry with optional path tags; no nested bookmark-tree sidebar).
- `Ctrl+K` searches across open tabs, pinned folders, `Saved`, `Reading list`, `Notes`, and `Visited` in one ranked palette.

---

## 5. Dock vs. overlay, Split Tabs, CLI Watch and Escape stack

### Page-width dock vs. overlay rule
Key docking on **resulting page width**, not raw window width:
- **Single-pane window:** Dock the right panel **only if the remaining page keeps `≥ 720 px`** (e.g., on a 1512 px display with a 232 px rail and 300 px panel, the page keeps `980 px ≥ 720 px` → docks).
- **Narrow Hyprland tile (`750 px` half-tile):** Remaining page would drop below 720 px → right panel **overlays** cleanly above the page with zero CEF resize/reflow.
- **2-pane Split Tab:** One window-level right panel at the right edge (never per pane), following the focused pane's host and note. Docks only if **each pane keeps `≥ 560 px`** (at 1512 px: overlays with left rail open since `490 px/pane < 560`; docks when left rail is folded since `606 px/pane ≥ 560`). If an overlay covers the pane you are annotating, `Ctrl+Alt+/` stacks the panes vertically.
- **Hysteresis & preference:** Re-evaluate on open and after resize settles (~32 px hysteresis so Hyprland resizing never flaps). Override with `panel.dock = "auto" | "overlay"`.
- **Ultra-narrow (`≤ 600 px`):** Left rail also becomes an overlay; at most one overlay stays open at a time.

### CLI Watch non-interference
- `Take over` and `Disconnect` remain in the trusted top watch strip below the 30 px top bar ([plan.md](plan.md)), so the right panel is never safety-critical.
- External CLI/agent activity **never** auto-opens the right panel, switches its active tab, or moves keyboard focus away from a human typing in `Note` or the page.

### Explicit Escape stack (top-first)
Escape dismisses floating surfaces and never silently rearranges docked layout or steals Escape from websites:

1. Text-input internals (IME composition, inline selection).
2. Trusted decision sheet (grant, hand-off) — dismisses card; pending request stays reachable.
3. Palette (`Ctrl+K`), workspace dropdown (`Ctrl+Shift+J`), `Ctrl+Tab` switcher.
4. Link preview (Peek).
5. Tab Overview (`Ctrl+Shift+A`).
6. Left rail overlay (at `≤ 600 px`).
7. Right panel **when Maximized** (restores to drawer) or **when Overlay** (closes cleanly).
8. **When Docked:** pressing `Esc` inside the right panel returns keyboard focus to the web page and leaves the panel open; pressing `Esc` in the page goes directly to the site.

---

## 6. Shortcuts, CLI and Lua configuration

### Keyboard shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+Shift+B` | Toggle Left Rail (`◧` at top-left, 0 px jump). |
| `Ctrl+Alt+B` / `Ctrl+Shift+.` | Toggle Right Panel (`◨•` at top-right) at last active tab (or `About`). |
| `Ctrl+Alt+E` | Maximize / Restore active Right Panel surface (`⤢`). |
| `Ctrl+Alt+N` | Open Right Panel directly to **`Note`** and focus editor (press again inside editor to close). |
| `Ctrl+Alt+A` | Open Right Panel directly to **`Agent`** (`omarchy agent --inline`) and focus the PTY. |
| `Ctrl+D` | Save / unsave current page to **`Saved`** bookmarks. |
| `Ctrl+Shift+D` | Save current page as plain `.md` to **`Read`** (Reading List). |
| `Ctrl+Shift+L` | Open **`Read`** (Reading List). |
| `Ctrl+H` | Open unified full-width **Archive** (`Visited · Reading list · Saved · Notes · Downloads`). |
| `Ctrl+J` | Open unified **Archive** directly at **`Downloads`** ([downloads-media.md](downloads-media.md)). |
| `F6` / `Shift+F6` | Cycle keyboard focus cleanly between Left Rail, Page, and Right Panel. |

### CLI & Lua actions

```sh
# Right panel control (owner-authorized)
omasium call panel.toggle --window w1
omasium call panel.open --tab note --window w1
omasium call panel.open --tab agent --window w1
omasium call panel.maximize --window w1
omasium call panel.restore --window w1

# Saved bookmarks (also callable with explicit organize grant)
omasium bookmark add --tab t12 --path dev/wayland
omasium bookmark list --query "hyprland" --json
omasium bookmark import bookmarks.html
omasium bookmark export --out bookmarks.html

# Owner-only Notes (explicitly denied to external clients & organize grant)
omasium note path --tab t12
omasium note append --tab t12 --text "- check EDID serial fallback"
omasium note open --scope workspace --workspace shell
```

```lua
-- ~/.config/omasium/config.lua
return {
  chrome = {
    topbar = "always", -- "always" (default, 0 px button jump) | "auto"
  },
  panel = {
    tabs = { "about", "note", "read", "saved", "agent" }, -- T3-style default; trim if desired
    dock = "auto",    -- "auto" (>= 720px page / >= 560px split pane) | "overlay"
    width = 300,      -- resizable 280..520
  },
  agent = {
    command = "omarchy agent --inline", -- follows omarchy-default-agent (~/.config/omarchy/defaults/agent)
    fallback_dir = "~/Work",            -- used when workspace has no linked project folder
  },
  notes = {
    dir = "~/Notes/omasium",
  },
}
```
