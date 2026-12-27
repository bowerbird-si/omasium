# Omasium Tab Organization, Pinned Folders and Cleanup Policy

16 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Feature tree](features.md) · [Arc research](arc-research.md) · [Windows & splits](windows.md) · [Right panel & Notes](right-panel.md) · [Reader & Reading List](reader.md) · [Memory architecture](memory.md) · [Sync](sync.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Decisions](decisions.md) · [Folders & pins mockup](../mockups/folders.html)

**Goal.** Give Omasium the calm, living organization people loved in Arc (Pinned Folders, Global Pins, Quick Stash) while staying minimal, keyboard-first, zero-RAM when collapsed, and strictly non-destructive by default.

---

## 1. The seven orthogonal organization primitives

Omasium avoids overlapping tab containers (such as Chrome’s separate bookmarks, reading list, tab groups, saved tab groups, and workspaces). Every primitive owns **one** clear job and stays invisible until used:

| Primitive | Scope | Single responsibility | Idle RAM cost |
| --- | --- | --- | --- |
| **1. Profile** (`Main`, `Studio`, `Private`) | Security & login boundary | Cookies, site storage, passkeys. **Main by default** — organizing tabs never requires a second login. | 0 until a tab wakes |
| **2. Workspace** (`Reading`, `shell`, `ginger` — optional) | Macro context | Separates tab lists, pins, folders, and optional Git/T3/Hyprland links (`Alt+1–9`, `Ctrl+Shift+J`). | 0 when inactive |
| **3. Global Pins** *(optional, max 4–6 icon tiles)* | Always reachable across workspaces | Everyday apps (Mail, Calendar, T3, Linear) kept 1 click away across every workspace. Each tile binds explicitly to a profile (`Main` by default) so switching workspaces never switches accounts. | Lazy / frozen |
| **4. Pins & Pinned Folders** *(max 2 levels)* | Persistent inside a workspace (or `Main`) | Living bookmarks and collapsible project clusters. Remember **both home URL and current URL**, reset on demand, and replace a separate bookmark bar. | **0 MiB** while cold |
| **5. Bounded 2-Pane Split Pair** | Atomic pair in 1 rail slot | Keeps 2 coupled pages together (PR + preview, Docs + localhost, Live + Reader, Human + CLI Watch); pinnable and detachable to Hyprland ([windows.md](windows.md)). | Freezes together |
| **6. Saved Bookmarks, Reading List & Archive (FTS5)** | Long-term archive off the left rail | Flat `Saved` bookmarks (`Ctrl+D`), plain-text `.md` Reading List (`~/Notes/reading/`, [reader.md](reader.md)) and 30-day searchable `Visited` memory — accessible in the T3-style Right Panel (`Read` / `Saved` + `Ctrl+Alt+E` Maximize), `Ctrl+K`, and unified Archive (`Ctrl+H`) ([right-panel.md](right-panel.md)). | **0 MiB Chromium** |
| **7. Notes (owner-only Markdown)** | Per-page & per-workspace scratchpad | Plain `.md` files in `notes.dir` keyed to cleaned canonical URL / pin ID or workspace, edited in the Right Panel's `Note` tab (or `$EDITOR`) and strictly excluded from external clients & agent grants ([right-panel.md](right-panel.md)). | **0 MiB Chromium** |

**Explicit non-goal for 1.0:** Do not add separate Chrome-style colored ephemeral Tab Groups alongside Pinned Folders. Pinned Folders, Workspaces, and Quick Stash cover the workflow without container ambiguity.

---

## 2. Pinned Folders in the vertical rail

Folders live inside the persistent pinned section of the rail (above the subtle divider separating persistent items from ephemeral open tabs). On a fresh window with no pins or folders, neither the divider nor any folder header appears.

```text
┌────────────────────────────┐
│ shell ⌄   @ruttydm · Main  │  ← Optional workspace header
│ 🔒 github.com        🔍 +  │  ← Persistent origin strip
├────────────────────────────┤
│ [✉] [📅] [T3] [⚙]          │  ← Optional Global Pins (hidden if empty)
├────────────────────────────┤
│ 📌 Review queue            │  ← Top-level Pin
│ ▾  Infra                   │  ← Expanded Folder (max depth 2)
│    • Staging preview       │     loaded tab (normal fg)
│    ◦ Grafana · metrics     │     cold/unloaded pin (dim fg · 0 MiB RAM)
│    ◦ Logs · rz             │     cold/unloaded pin
│ ▸  Docs & specs         4  │  ← Collapsed Folder (4 items · 0 MiB)
│ ▤  #482 | QScreen          │  ← Pinned 2-pane Split Pair
├────────────────────────────┤  ← Subtle hairline
│    Zero-Copy DMA-BUF       │  ← Ordinary open tabs
│    Release checklist       │
└────────────────────────────┘
```

### Folder contract

- **Maximum depth of 2:** e.g., `Infra / Staging`. Deep multi-level bookmark trees belong in searchable bookmarks (`Ctrl+K`) or the plain-text Reading List, never in a 232 px sidebar.
- **Pin semantics on every child:** Each item inside a folder remembers its saved **home URL** and its **current navigated URL**. Reset a single item (`Reset pin`) or the whole folder (`Reset folder pins`).
- **Zero-RAM cold storage ([memory.md](memory.md)):** Unopened items in folders remain lightweight Rust metadata (`~4 KiB`, no `CefBrowser`) rendered subtly dimmer (`--dim`) until clicked. Collapsing a folder can optionally hibernate its loaded non-protected children after a grace period.
- **Active focus visibility when collapsed:** If the active tab lives inside a collapsed folder, the collapsed folder row shows the thin `--a` accent left edge (and retains any audio/draft status indicator).
- **Predictable `Ctrl+1–9` numbering:** Holding `Ctrl` (180 ms) numbers visible top-level rail entries; collapsed folder contents never shift top-level shortcut numbers. Typing a folder name in `Ctrl+K` expands it, jumps to any child, or creates a tab inside it.
- **Standard HTML bookmarks interop:** Importing standard `bookmarks.html` creates matching Omasium folders and pins cleanly; exporting writes standard nested HTML folders back out.

---

## 3. Tab cleanup policy: manual by default, fully configurable

Because Omasium’s memory engine ([memory.md](memory.md)) freezes and hibernates idle tabs down to ~4 KiB automatically, **keeping ordinary tabs open does not force RAM pressure**. Omasium therefore never discards or removes a user’s tabs unexpectedly:

- **Default (`cleanup.mode = "off"`):** Ordinary tabs stay open until the user closes or stashes them.
- **No permanent Tidy/Sweep button in the rail:** The separator between persistent pins/folders and ordinary open tabs stays a pure hairline — never a persistent button nagging you to clean up.
- **Manual Quick Stash (palette, CLI & optional keybind):** Invoked deliberately from the command palette (`Ctrl+K` / `Ctrl+Shift+P` → `> Stash open tabs`), the CLI (`omasium call workspace.stash_tabs`), or an optional user Lua keybinding. Sweeps eligible ordinary tabs into a dated collapsed folder (e.g., `Stashed · 16 Dec (7)`), immediately hibernating them to **0 MiB RAM** while keeping the ordered group 1 click away and undoable.
- **Opt-in automatic cleanup (configurable globally or per workspace in `config.lua` & settings):**
  - `mode = "off"` *(default)* — never auto-archive or auto-stash.
  - `mode = "stash_to_folder"` — moves eligible idle ordinary tabs into a dated collapsed folder (e.g. `Stashed · 16 Dec`) after `after` duration; reversible with one click.
  - `mode = "archive"` — moves eligible idle ordinary tabs out of the rail into a local searchable **Archived tabs** view (ordered group restore, never silently deleted).
  - **Built-in protections (always respected unless overridden):** Active tab, pinned tabs & folder items, Global Pins, tabs with unsaved form drafts, audio/WebRTC tabs, active downloads, active CLI loans/hand-offs, and optionally pinned split pairs are never swept.

---

## 4. Visual navigation: hover previews and Tab Overview

Both surfaces reuse the bounded compressed thumbnail cache already maintained by [memory.md](memory.md) (~20–45 KiB per tab in GPUI, ≤ 16 MiB cap), so visually browsing dozens of tabs **never wakes a single frozen or cold `0 MiB` Chromium renderer**.

### Hover tab preview card
- **Intent-delayed & flicker-free:** Hovering any rail item (ordinary tab, pin, folder item, or Global Pin) waits ~220–280 ms before appearing beside the rail, then glides **instantly (0 ms)** as the pointer moves between rows.
- **Contents:** 16:10 cached thumbnail, full title, host/route, profile badge (`Main` / `Studio`), RAM/lifecycle state (`Awake · 52 MiB`, `Frozen`, or `Cold · 0 MiB`), and protection flags (`Unsaved draft`, `♫ Audio`, or drifted home URL).
- **Privacy & opt-out:** Never captures or shows page thumbnails for Private windows or private 2FA hand-off tabs (shows a masked lock card instead). Configurable in `config.lua` (`rail.hover_preview = true`, `rail.hover_delay_ms = 240`).

### Safari-style Tab Overview (tiled zoom-out mode)
- **Trigger:** `Ctrl+Shift+A`, pinch-out trackpad gesture, rail footer grid button, or palette (`> Tab overview` / `omasium call overview.toggle`).
- **Behavior:** Smoothly zooms out from the current tab into a responsive visual grid of all tabs in the window/workspace, grouped into **Open tabs** and **Pins & folders**:
  - Instant search box (`Filter tiled tabs, folders, hosts…`) + quick filter pills (`All`, `Open tabs`, `Pins & folders`, `Awake only`).
  - Full keyboard navigation (`← ↑ ↓ →`, `Enter` to zoom into the selected tab, `Del` / `×` to close an ordinary tab, `Esc` to zoom back).
  - Zero Chromium wake-ups: every cold/frozen tile renders from its cached thumbnail; Private windows and active 2FA hand-offs render masked tiles.

## 5. Additional lightweight primitives

- **Parent-opener tracking (`opener_tab_id`):** Every tab records the `TabId` that opened it (single field in `omasium-core`). Closing a child tab returns focus to its parent tab, and the palette offers **`Close tabs opened from here`**. Optional subtle 1-level indentation can be enabled via `rail.nest_opened_tabs = true` (off by default).
- **Dynamic Live Folders via Lua & CLI (Phase 9 / 13):** Instead of hardcoding third-party OAuth integrations (GitHub, Linear) into the browser binary, `omasium` exposes `folder.sync_items` so a short user Lua script or external tool can keep a folder populated (e.g. open PRs from `gh pr list`, assigned issues, or running local dev servers) under the user’s own credentials and schedule.
- **Site routing rules (Phase 13, opt-in):** Declarative `sites[host]` rules in `config.lua` can route external links from terminals or T3 into a preferred workspace and profile (prompting whenever the destination is ambiguous).

---

## 6. Full CLI, Lua and agent-organization control

Every organization primitive — **workspaces, Global Pins, pins, Pinned Folders, split pairs, multi-window detach/attach, Quick Stash, Tab Overview, Reader Mode, Reading List, memory hibernation, and sync** — registers in the single `omasium-protocol` action catalog ([cli.md](cli.md)). Anything a human can drag, click, or toggle in the rail is 100% controllable from the `omasium` CLI, Lua scripts (`omasium run`), and authorized external agents.

### Scoped `organize` grant for external agents

External agents in T3 or the terminal start isolated and cannot see human tabs. When the owner deliberately asks an agent to organize their browser (e.g., *"group my 25 open tabs into topic folders"*), the client requests a dedicated **`organize` grant** via `supervision.request_grant` with `{"scope":"organize"}` (or calls an organize action with `--request-approval`). Omasium shows a distinct **"Organize tabs and folders"** approval sheet — separate from browsing access so existing browsing `"Approve session"` / `"Always allow"` grants never silently gain folder-organization access, and organize grants never gain page reads, clicks, cookies, or tab creation/closing:

- **Bound & revocable:** Bound to the verified peer executable (`omasium-ctl` / `omasium-mcp`) + SHA-256 digest + `--client-id` + browser profile, persisted separately from browsing grants, stripped on profile backup restore, and immediately revocable via **Disconnect** or **Disconnect all**.
- **Metadata-only visibility:** The agent can call `organization.snapshot` and `tab.list` to read tab IDs, titles, redacted URLs/origins, workspace IDs/names (`workspace_id` is `null` for the default `Main` workspace window and `ws_<ULID>` for named workspaces), folder hierarchy, split pairs, pin state, and awake/cold lifecycle tiers. It receives **no cookies, no page DOM/body content, no form input values, no notes, no vault/passkey access, and zero visibility into Private windows or tabs**.
- **Non-destructive rail organization:** With an approved organize grant, an external client can call `folder.create`, `folder.rename`, `folder.move`, `folder.reorder`, `folder.toggle`, `tab.move` (strictly into a folder or `null` to ungroup — cross-window moves remain owner-only), `tab.reorder`, `organization.apply` (including zero-mutation `--dry-run` preview and intra-batch folder `ref`s), and `organization.undo`. Moving a tab into or out of a folder (or undoing a move) preserves its live `ViewId` and page state without reloading, and folders + membership persist across browser restarts. `folder.delete` stays excluded from external organize grants because deleting a `Pinned` folder drops cold pins.
- **Atomic, own-batch-only undo (`organization.apply` / `organization.undo`):** Every multi-step agent reorganization executes inside a recorded `batch_id` transaction (supporting `--dry-run` preview first; non-`organization.apply` calls with `--dry-run` fail clearly without mutating state). External `organization.undo` is strictly limited to batches created by that same client and reverts the entire batch in one step without reloading live tabs.

### Sync-ready Phase 4 tables (`omasium-store`)

Designed with ULIDs, HLC timestamps, and soft-delete tombstones so folders, global pins, and stashed groups sync seamlessly via [docs/sync.md](sync.md):

- `folders`: `folder_id` (ULID), `workspace_id`, `parent_folder_id` (nullable, depth ≤ 2), `title`, `sort_key` (fractional index), `kind` (`pinned | stashed | dynamic`), `hlc`, `deleted_at_hlc`
- `global_pins`: `pin_id` (ULID), `profile_id`, `title`, `home_url`, `sort_key`, `hlc`, `deleted_at_hlc`
- `tabs`: adds `folder_id` (nullable), `home_url` (nullable), `opener_tab_id` (nullable)
- `org_batches`: bounded local undo log of atomic organization transactions (`batch_id`, `actor`, `workspace_id`, `inverse_ops_json`, `created_at`)

### Complete organization action catalog

| Domain | Action IDs |
| --- | --- |
| **Inspection** | `organization.snapshot` (full metadata tree of workspaces, global pins, folders, pins, splits & open tabs in JSON), `tab.list`, `window.list` |
| **Folders** | `folder.create`, `folder.rename`, `folder.move`, `folder.reorder`, `folder.toggle`, `folder.delete`, `folder.reset_pins`, `folder.hibernate`, `folder.sync_items` |
| **Pins & Global Pins** | `pin.add`, `pin.remove`, `pin.set_home`, `pin.reset`, `pin.move`, `global_pin.add`, `global_pin.remove`, `global_pin.reorder`, `global_pin.set_profile` |
| **Tabs, Splits & Windows** | `tab.move`, `tab.reorder`, `tab.close`, `tab.close_children`, `tab.hibernate`, `tab.keep_awake`, `tab.split`, `tab.unsplit`, `tab.swap_panes`, `tab.flip_split`, `tab.detach`, `tab.attach` |
| **Stash, Overview & Batch** | `workspace.stash_tabs`, `workspace.undo_stash`, `overview.toggle`, `organization.apply` (`--dry-run`), `organization.undo` |
| **Reader & Reading List** | `reader.toggle`, `page.copy_markdown`, `reading_list.save`, `reading_list.list`, `reading_list.search`, `reading_list.status` |

### CLI & Lua workflow examples

```sh
# 1. Request explicit "Organize tabs and folders" approval for an external client
omasium-ctl --json call supervision.request_grant --auth-kind external --client-id tab-organizer \
  --args '{"scope":"organize","reason":"Group open tabs into rail folders"}'
omasium-ctl --json call supervision.status --auth-kind external --client-id tab-organizer

# 2. Inspect metadata-only snapshot (folders, workspaces, tabs; no page bodies/cookies/Private)
omasium-ctl --json call organization.snapshot --auth-kind external --client-id tab-organizer
omasium-ctl --json call tab.list --auth-kind external --client-id tab-organizer

# 3. Direct folder & tab organization (preserves live tabs without reloading; survives restart)
omasium-ctl --json call folder.create --auth-kind external --client-id tab-organizer \
  --args '{"title":"Docs"}'
omasium-ctl --json call tab.move --auth-kind external --client-id tab-organizer \
  --tab tab_01... --args '{"folder_id":"fld_01..."}'
omasium-ctl --json call tab.reorder --auth-kind external --client-id tab-organizer \
  --tab tab_01... --args '{"index":0}'

# 4. Preview and apply an atomic batch with intra-batch folder refs, then undo in one step
omasium-ctl --json call organization.apply --auth-kind external --client-id tab-organizer --dry-run \
  --args '{"label":"Group docs","ops":[{"action":"folder.create","title":"Docs","ref":"docs"},{"action":"tab.move","tab_id":"tab_01...","folder_id":"docs"}]}'
omasium-ctl --json call organization.apply --auth-kind external --client-id tab-organizer \
  --args '{"label":"Group docs","ops":[{"action":"folder.create","title":"Docs","ref":"docs"},{"action":"tab.move","tab_id":"tab_01...","folder_id":"docs"}]}'
omasium-ctl --json call organization.undo --auth-kind external --client-id tab-organizer --batch batch_01...
```

```lua
-- ~/.config/omasium/workflows/organize-shell.lua
local snap = omasium.call("organization.snapshot", { workspace = "shell" })
local ops = {}

local docs_folder = omasium.call("folder.create", {
  workspace = "shell",
  title = "Docs & Specs",
  if_missing = true,
}).folder_id

for _, tab in ipairs(snap.ordinary_tabs) do
  if not tab.protected and tab.host:match("doc%.qt%.io|wayland%.app|docs%.rs") then
    table.insert(ops, { action = "tab.move", tab = tab.id, folder = docs_folder })
    table.insert(ops, { action = "tab.hibernate", tab = tab.id })
  end
end

omasium.call("organization.apply", { workspace = "shell", ops = ops })
```

### Lua configuration (`~/.config/omasium/config.lua`)

```lua
return {
  rail = {
    global_pins_max = 6,
    show_cold_dim = true,
    hover_preview = true,
    hover_delay_ms = 240,
    nest_opened_tabs = false, -- subtle 1-level child nesting, opt-in
  },

  cleanup = {
    mode = "off", -- "off" (default) | "stash_to_folder" | "archive"
    after = "24h",
    protect = { "active", "pinned", "drafts", "audio", "downloads", "loans", "splits" },
  },

  workspaces = {
    {
      name = "shell",
      cleanup = { mode = "stash_to_folder", after = "12h" }, -- optional per-workspace override
    },
  },
}
```

---

## 7. Roadmap placement

| Phase | Deliverable |
| --- | --- |
| **Phase 4 · Browser state & actions** | Add `folders`, `global_pins`, and `opener_tab_id` to `omasium-core` / `omasium-store` (ULID + HLC + tombstones) plus folder/stash/overview action IDs and Lua config validation (tested headlessly). |
| **Phase 5 · Browsing alpha** | Ship top-level Pins, **Pinned Folders** (depth ≤ 2, home URL + reset, HTML bookmark import/export), **Hover tab previews** & **Safari-style Tab Overview (`Ctrl+Shift+A`)** powered by cached thumbnails, **Quick Stash** (palette/CLI only — no rail button), `opener_tab_id` smart focus return, and opt-in configurable cleanup (`mode = "off"` by default). |
| **Phase 7 · Workspaces & accounts** | Add optional **Global Pins** (bound explicitly per profile across workspaces) and per-workspace cleanup overrides. |
| **Phase 9 / 13 · Programmable & later** | Expose `folder.sync_items` for Lua/CLI-driven **Live Folders** and opt-in declarative **site routing rules** in `config.lua`. |
