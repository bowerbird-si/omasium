# Omasium Open Design & Functionality Backlog (Decide Later)

17 December 2026 · [Product plan](plan.md) · [Decisions](decisions.md) · [Implementation plan](implementation.md) · [Feature tree](features.md) · [Memory](memory.md) · [Right panel](right-panel.md) · [Windows & splits](windows.md) · [Organization](organization.md) · [Reader](reader.md) · [Sync](sync.md)

**Purpose.** Track high-leverage UX surfaces and daily-driver functionality that are intentionally parked for later design passes — so nothing gets forgotten, without stalling Phase 2–4 engineering.

---

## Quick index

| # | Area | Decide before | Priority |
| --- | --- | --- | --- |
| 1 | [Native Ad, Tracker & Cookie-Banner Shield (`adblock-rust`)](#1-native-ad-tracker--cookie-banner-shield-adblock-rust) | Phase 3 / 5 | High |
| 2 | [External Links, "Little Omasium" & Site Routing Rules](#2-external-links-little-omasium--site-routing-rules) | Phase 6 / 7 | High |
| 3 | [Downloads, Media Controls & Auto Picture-in-Picture](#3-downloads-media-controls--auto-picture-in-picture) | Phase 5 / 6 | High |
| 4 | [DevTools, "Inspect → Agent" Bridge & Native Page Capture](#4-devtools-inspect--agent-bridge--native-page-capture) | Phase 5 / 9 | High |
| 5 | [Omarchy Web-App / SSB Runtime (`omasium --app`)](#5-omarchy-web-app--ssb-runtime-omasium---app) | Phase 6 | Medium |
| 6 | [Extensions, Password Managers & Autofill Chrome](#6-extensions-password-managers--autofill-chrome) | Phase 3 / 5 | High |
| 7 | [New Tab (`Ctrl+T`), Omnibox Bangs & URL Cleaning](#7-new-tab-ctrlt-omnibox-bangs--url-cleaning) | Phase 5 | Medium |
| 8 | [Arc-Style Site Boosts & Element Zapper (Plain CSS/Lua)](#8-arc-style-site-boosts--element-zapper-plain-csslua) | Phase 8 / Post-1.0 | Medium |
| 9 | [Find-in-Page (`Ctrl+F`), PDF Viewer (+ PDF→Markdown) & Print](#9-find-in-page-ctrlf-pdf-viewer--pdfmarkdown--print) | Phase 5 / 8 | Medium |
| 10 | [First-Run Import Wizard & Settings UI vs. `config.lua`](#10-first-run-import-wizard--settings-ui-vs-configlua) | Phase 5 / 8 | Medium |

---

## Tier 1 · Highest-leverage daily-driver gaps

### 1. Native Ad, Tracker & Cookie-Banner Shield (`adblock-rust`)
- **Current state:** Relying on Phase 3 proving uBlock Origin Lite works inside windowless CEF ([implementation.md](implementation.md#phase-3-compatibility-decisions)).
- **Why decide:** Windowless CEF Alloy mode has known extension-UI limitations. Embedding Brave's pure-Rust filter crate (`adblock-rust`) directly in CEF's `CefResourceRequestHandler` provides zero-JS-overhead network & cosmetic filtering out of the box, cuts per-tab RAM/CPU by ~15–30% (synergizing with [memory.md](memory.md)), and removes annoying cookie banners automatically.
- **Options to decide later:**
  - Built-in Rust Shield **on by default** (EasyList + EasyPrivacy + cookie-consent list, auto-updating locally) with a quiet per-site toggle in the Right Panel's `About` tab + `omasium shield toggle` + Lua `sites["example.com"].shield = false`.
  - Or strictly extension-only (uBlock Origin Lite) if Phase 3 proves flawless Alloy extension support.

### 2. External Links, "Little Omasium" & Site Routing Rules
- **Current state:** Marked *"Explore"* in [decisions.md](decisions.md#arc-workflows) and [features.md](features.md#11-later-and-exploratory-work).
- **Why decide:** Clicking links in T3 Code, Slack, Discord, or email on Hyprland either hijacks your active browser window or opens in the wrong profile/workspace.
- **Options to decide later:**
  - **Little Omasium:** Optional floating Hyprland quick-peek window (`--peek`) for external app links, with one-chord `Promote to workspace` (`Ctrl+O`) and instant `Esc` dismissal.
  - **Lua Site Routing:** Optional URL/host rules in `config.lua` (e.g. `github.com/ginger/*` → `ginger` workspace / `Studio` profile; `localhost:*` → active dev workspace) with explicit account preview whenever destination is ambiguous.

### 3. Downloads, Media Controls & Auto Picture-in-Picture
- **Current state:** Only single-line mentions in [features.md](features.md#1-everyday-browsing).
- **Why decide:** Everyday browsing needs frictionless file downloads and background audio/video control without adding permanent toolbar icons to the 30 px top bar ([right-panel.md](right-panel.md)).
- **Options to decide later:**
  - **Downloads:** Transient progress pill in the 30 px top bar *only* while downloading (disappears cleanly after completion), plus drag-out from Omasium directly into T3 Code/Slack/terminals, instant path copy, and `Archive → Downloads` (or `Ctrl+J`).
  - **Media & Auto-PiP:** Per-tab mute toggle in the left rail, subtle audio indicator in the top bar when the rail is folded, and opt-in **automatic Hyprland floating Picture-in-Picture** when switching away from a playing video tab (Arc/Zen style).

### 4. DevTools, "Inspect → Agent" Bridge & Native Page Capture
- **Current state:** Only *"owner developer tools"* in [features.md](features.md#1-everyday-browsing).
- **Why decide:** Omasium is built for developers living in Hyprland and coding agents.
- **Options to decide later:**
  - **DevTools placement:** Separate Hyprland-tiled DevTools window (zero GPUI layout squeeze) vs. docked bottom/right split vs. user preference.
  - **"Inspect → Agent":** One-click action from Inspect/DevTools sending the selected DOM node, computed styles, and recent console/network errors straight into the Right Panel's `Agent` tab ([right-panel.md](right-panel.md#25-embedded-omarchy-default-agent-agent-tab)).
  - **Native Page Capture (`Ctrl+Shift+X`):** Built-in CEF viewport, element, and scrollable full-page screenshots going straight to clipboard, Page Note (`.md` image embed), or the `Agent` tab.

---

## Tier 2 · Power-user & Omarchy-native superpowers

### 5. Omarchy Web-App / SSB Runtime (`omasium --app`)
- **Why decide:** Omarchy's `omarchy-webapp-*` launchers currently spin up separate heavy Chromium instances for each web app.
- **Options to decide later:** Chromeless `omasium --app=<url> [--profile=Main]` mode (no rail, no top bar, native Omarchy theme + window class) sharing the single human `omasium-cef` host and existing `Main`/`Studio` logins — saving hundreds of MiB across pinned Omarchy web apps.

### 6. Extensions, Password Managers & Autofill Chrome
- **Why decide:** Even once Phase 3 proves Chrome extensions and native messaging work in CEF, extension buttons must not turn the minimal 30 px top bar into icon clutter.
- **Options to decide later:** Keep extensions tucked inside `About` / `Ctrl+K` by default, allowing at most 1–2 user-pinned action slots (e.g., Bitwarden/1Password) next to `◨•`; define native GPUI anchoring for extension action popups, autofill menus, and Linux passkey/WebAuthn prompts.

### 7. New Tab (`Ctrl+T`), Omnibox Bangs & URL Cleaning
- **Why decide:** Clicking the centered `+` under the tabs ([right-panel.md](right-panel.md)) or pressing `Ctrl+T` is one of the highest-frequency actions in any browser.
- **Options to decide later:**
  - **New Tab behavior:** Arc-style centered floating command bar over the current page (zero white flash, zero news feed — tab only spawns once you press Enter) vs. an optional quiet start canvas showing pins/recent workspaces.
  - **Omnibox power features:** Lua search bangs (`!gh`, `!crates`, `!arch`, `!mdn`), instant local `localhost:<port>` discovery, inline math/unit conversion, and automatic UTM/tracking-parameter stripping on copy & paste.

### 8. Arc-Style Site Boosts & Element Zapper (Plain CSS/Lua)
- **Why decide:** Many Arc users rely on lightweight per-site styling tweaks (hiding feeds/sidebars, adjusting reading width/fonts).
- **Options to decide later:** Store per-host CSS cleanly in `~/.config/omasium/sites/<host>.css` (syncable via [sync.md](sync.md) and editable by the `Agent` tab), paired with a 1-click **"Zap element"** picker in the palette that appends `display: none !important` rules cleanly.

---

## Tier 3 · Quiet finishing-touch UX

### 9. Find-in-Page (`Ctrl+F`), PDF Viewer (+ PDF→Markdown) & Print
- **Options to decide later:** Clean compact Find overlay anchored under the 30 px top bar (match count, case/regex toggles, scrollbar match ticks, zero page shift), native PDF viewing polish, and extending `omasium-extract` ([reader.md](reader.md)) to convert PDFs into plain-text Reading List `.md` files.

### 10. First-Run Import Wizard & Settings UI vs. `config.lua`
- **Options to decide later:** Smooth Day-1 importer for Vivaldi, Arc, Chrome, and Firefox (bookmarks → Pinned Folders / Saved, search engines, history, password-manager guidance), plus a quiet native Settings view that clearly marks keys owned by `config.lua` ([configuration.md](configuration.md)) without clobbering user-written Lua.
