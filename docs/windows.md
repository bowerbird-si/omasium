# Omasium Multi-Window and Split-Tab Architecture

16 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Feature tree](features.md) · [Arc research](arc-research.md) · [Memory architecture](memory.md) · [Reader & Reading List](reader.md) · [Sync](sync.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Decisions](decisions.md) · [Split & multi-window mockup](../mockups/split.html)

**Goal.** Let Omarchy users work across multiple monitors, Hyprland tiles, and side-by-side web pages with zero duplicate Chromium processes, unambiguous site identity, and seamless movement between **real Hyprland windows** and **bounded 2-pane in-window splits**.

---

## 1. Division of labor: Hyprland windows vs. in-window splits

On Omarchy, Hyprland already provides a first-class tiling window manager, while GPUI + windowless CEF renders pages as owned GPU texture slots inside one scene. Omasium uses **both** with a clear boundary instead of forcing one to imitate the other:

| Workflow | Mechanism | Why |
| --- | --- | --- |
| Browser beside Ghostty, T3, or Neovim | **Hyprland window (`Open beside` / Detach)** | Shares compositor resize, swap, float, monitor movement, and focus rules across all apps. |
| 3–4 pages spread across wide/multi displays | **Multiple Hyprland windows** | Avoids turning the browser into a nested tiling WM with competing focus chords. |
| **Paired working context** (PR diff + staging preview, Docs + localhost, Live page + GPUI Reader/Markdown, Human tab + Watched CLI tab) | **Bounded 2-pane in-window split** | Lives as **one paired rail slot (`Ctrl+digit`)**, switches atomically with tabs/workspaces, survives session restore and sync as a pair, and fits cleanly inside one Hyprland tile. |

**Hard design cap:** In-window splits are strictly **2 panes maximum** (horizontal side-by-side or vertical stacked). Never build recursive N-way layout trees inside GPUI; for 3+ simultaneous tiles, detach into real Hyprland windows.

---

## 2. How multiple Omasium windows work

### Process and memory topology

- **One desktop process (`omasium`) + one shared human `omasium-cef` host** serve **all** human windows and human profiles ([memory.md](memory.md#13-host-profile-and-failure-boundaries)).
- Opening a second or third Omasium window creates only a new Wayland GPUI window and its owned GPU swap slot(s) (~10–25 MiB overhead) — **never** a second Chromium browser, GPU, network, or zygote process tree.
- External CLI agent workers remain separately OS-confined processes regardless of which window watches them.

### Hybrid tab and workspace ownership

| Window type | Tab list ownership | Behavior across multiple windows |
| --- | --- | --- |
| **Ordinary window** (no workspace) | Window-local tab list | Opening a second `Main` window on another monitor stays completely independent of Window 1. |
| **Named workspace** (e.g. `shell`, `ginger`) | Shared workspace pins + single-owner live tabs | Workspace pins are accessible from any window showing that workspace, while each **live tab** is displayed in **at most one pane/window at a time** (never cloning a live `CefBrowser`). |
| **Detached / `Open beside` window** (`Ctrl+Shift+O`) | Single live tab (or detached split pane) | Moves the existing live `CefBrowser` into a real Hyprland Wayland window with **zero reload** — preserving profile, unsaved form drafts, DOM state, and scroll position. |

### Auto-folded detached windows & cross-window focus

- **Auto-folded rail on detach:** Windows created by `Detach tab` or `Open beside` start with their **vertical rail folded** (showing only the slim browser-owned top origin strip). Two tiled Omasium windows side-by-side save ~232 px of redundant rail chrome automatically; pressing `Ctrl+Shift+B` unfolds the rail if the window grows into a full session.
- **Re-attach (`Ctrl+Shift+I`):** Merges a detached window cleanly back into its source window (either as an adjacent tab or directly into a 2-pane split) and closes the empty Hyprland window.
- **Cross-window `Ctrl+K`:** Searches tabs across **all** open Omasium windows (current window first, then other windows labeled with their Hyprland display and workspace slot). `Enter` focuses the existing window via Hyprland without duplicating the tab; `Shift+Enter` pulls the tab into the current window.

---

## 3. Bounded 2-pane in-window splits

### Visual, identity, and focus contract

1. **One paired rail row:** A split pair occupies **one `Ctrl+1–9` tab slot** in the vertical rail, showing both site icons/titles joined cleanly. Switching to another tab and back restores both panes atomically.
2. **Pinnable splits:** A split pair can be pinned just like a single tab (e.g., *Review Queue | Staging*). Each pane keeps its own saved home URL and can be reset independently.
3. **Mandatory per-pane origin bar:** Every pane renders its own slim, browser-owned header outside web content displaying:
   - Committed host (and protocol warning if insecure)
   - Profile pill whenever the pane’s actual profile differs from `Main` or the sibling pane’s profile (e.g., `Main` left, `Studio` right)
   - Quiet pane actions: **Swap**, **Flip axis**, **Detach to Hyprland (`Ctrl+Shift+O`)**, **Unsplit**, and **Close pane**
4. **Unambiguous active pane focus:**
   - The **focused pane** carries the thin accent top edge (`--a`) and owns keyboard input, `Ctrl+L`, `Ctrl+R`, `Alt+←/→`, `Ctrl+Alt+R` (Reader mode), `Ctrl+Shift+M` (Copy Markdown), and `Ctrl+Shift+.` (Tab details).
   - Clicking a pane or pressing `Ctrl+Alt+←/→` moves focus cleanly between panes without colliding with `Alt+←/→` (web history) or `Super+…` (Hyprland window focus).
5. **Divider interaction:** Drag the 4 px hit-target divider smoothly between `25%` and `75%`; double-click resets to `50% / 50%`. Both panes resize cleanly with physical pixel alignment (Phase 2 scaling rules).

### Independent profiles, Reader Mode, and CLI supervision

- **Strict per-pane isolation:** Each pane has its own `tab_id`, `profile_id`, `document_generation`, and origin. Splitting a `Main` tab beside a `Studio` tab — or beside an isolated **watched CLI agent tab** — never shares cookies, storage, or CLI grants across the divider. A watched pane keeps its trusted green/gold supervision strip (`Watch` / `Take over` / `Disconnect`) scoped strictly to that pane.
- **Native GPUI Reader synergy:** Splitting a live web page beside **GPUI Reader Mode** or a **Reading List `.md` file** ([reader.md](reader.md)) consumes only **1** Chromium GPU swap slot instead of 2.
- **RAM lifecycle alignment ([memory.md](memory.md)):**
  - GPU swap slots are budgeted **per visible pane** (at most 2 per window).
  - While a split pair is active, the focused pane is `T0: Active` and its sibling is `T1: Visible-Unfocused` (so neither freezes while visible).
  - Switching to another tab transitions **both** panes together to hidden → throttled → `T3: Frozen`.

### Motion language

Omasium uses brief, crisp, interruptible easing (`~160–200 ms`, `cubic-bezier(0.22, 1, 0.36, 1)`) aligned with the Omarchy shell, with automatic instant-cut fallback when `splits.animate = false` or reduced motion is enabled:

| Transition | Animation |
| --- | --- |
| **Open split** | Primary pane compresses smoothly (`100% → 50%`) as the secondary pane slides in from the split edge; rail row morphs into a paired badge. |
| **Swap panes** | Subtle horizontal/vertical cross-glide (`±14 px` spring settle) while paired rail titles flip order. |
| **Flip axis (H ↔ V)** | Smooth container cross-layout between side-by-side and stacked panes (ideal for narrow Hyprland tiles). |
| **Detach to Hyprland** | Secondary pane slides out of the frame as Window 1 contracts to its left tile and Window 2 springs open beside it with its rail folded. |
| **Re-attach into split** | Detached Window 2 closes as its live view glides back into Window 1’s secondary slot (zero page reload). |

---

## 4. Phase 4 core model, actions, shortcuts and Lua config

### Sync-ready Phase 4 state model (`omasium-core`)

Model a window’s displayed content slot cleanly from day one in Phase 4 so Phase 5 can ship `Single` + Hyprland detach immediately while Phases 7–8 enable 2-pane splits with **zero state or SQLite schema refactor**:

```rust
pub enum ContentSlot {
    Single(TabId),
    Split {
        pair_id: Ulid,          // Stable ID for restore, pinning & multi-device sync
        axis: SplitAxis,        // Horizontal (side-by-side) | Vertical (stacked)
        ratio: f32,             // Clamped 0.25..=0.75
        primary: TabId,
        secondary: TabId,
        focused: SplitPane,     // Primary | Secondary
    },
}
```

### Direct shortcuts

No prefix key, no `Alt+letter` reserved in ordinary page input, and `Ctrl+Space` stays free ([plan.md](plan.md#direct-keys)):

| Keys | Action ID | Result |
| --- | --- | --- |
| `Ctrl+Shift+O` | `tab.detach` | Detach focused tab (or focused split pane) into a real Hyprland window (auto-folded rail). |
| `Ctrl+Shift+I` | `tab.attach` | Re-attach detached window back into its source window or split. |
| `Ctrl+Shift+V` | `tab.split` | Split current tab with recent tab, URL, or link (`Open link in split`). |
| `Ctrl+Alt+← / →` | `tab.focus_pane` | Move focus between primary and secondary split panes. |
| `Ctrl+Alt+X` | `tab.swap_panes` | Swap primary and secondary panes. |
| `Ctrl+Alt+/` | `tab.flip_split` | Toggle split axis between side-by-side (horizontal) and stacked (vertical). |
| `Ctrl+Alt+U` | `tab.unsplit` | Unsplit pair back into two normal adjacent tabs. |

### Action catalog and CLI

```sh
# Multi-window control
omasium call window.list --json
omasium call tab.detach --tab t12 --fold-rail true
omasium call tab.attach --tab t12 --window w1 --as split

# Bounded 2-pane split control (tabs keep independent stable IDs)
omasium call tab.split --tabs t12,t14 --axis horizontal --ratio 0.55
omasium call tab.swap_panes --window w1
omasium call tab.flip_split --window w1
omasium call tab.unsplit --window w1
```

### Lua configuration (`~/.config/omasium/config.lua`)

```lua
return {
  windows = {
    detached_fold_rail = true, -- auto-fold rail on Detach / Open beside
    cross_window_search = true,
  },
  splits = {
    default_axis = "horizontal", -- "horizontal" | "vertical"
    default_ratio = 0.5,         -- clamped 0.25..0.75
    animate = true,
  },
}
```

---

## 5. Verification gates and phased rollout

### Headless & interactive verification

- **Phase 4 headless (`omasium-core`):** Verify `ContentSlot` state transitions (`Single` ↔ `Split`, swap, flip, ratio clamping, closing one pane collapses cleanly to `Single`, closing a tab never leaves a dangling pane, restore/sync preserves pair ULIDs, cross-window tab pull never creates duplicate live owners).
- **Phase 6 Wayland/Hyprland:** Detach a tab with an active draft and scrolled form via `Ctrl+Shift+O`; verify zero reload, auto-folded rail, preserved profile, and clean re-attach via `Ctrl+Shift+I`.
- **Phase 7–8 Split UI & GPU:** Verify 2-pane DMA-BUF rendering at 1×/1.25×/2×, per-pane origin visibility, focused-pane keyboard/IME/clipboard isolation, dragging divider without stale frames, splitting `Main` beside a watched CLI tab with independent revocation, and freezing both panes together when switching away.

### Roadmap placement

| Phase | Deliverable |
| --- | --- |
| **Phase 4 · Browser state & actions** | Define `ContentSlot` enum, pair ULIDs in `omasium-store`, and split/detach action IDs in `omasium-protocol` (tested headlessly). |
| **Phases 5–6 · Alpha & Omarchy desktop** | Ship multi-window shared `omasium-cef` host, zero-reload `Detach` / `Open beside` (`Ctrl+Shift+O`) with auto-folded rail, `Re-attach` (`Ctrl+Shift+I`), and cross-window `Ctrl+K`. |
| **Phases 7–8 · Workspaces & daily-use beta** | Enable bounded **2-pane in-window Split View** in GPUI (paired rail row, pinnable splits, draggable divider, Reader+Live split, Split ↔ Detach conversion, and smooth motion). |
