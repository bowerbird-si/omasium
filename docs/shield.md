# Omasium Native Rust Shield (`omasium-shield`)

17 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Decisions](decisions.md) · [Memory architecture](memory.md) · [Right panel](right-panel.md) · [Sync](sync.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Open design backlog](open-questions.md)

**Goal.** Ship world-class ad blocking, tracker protection, cookie-banner removal, and pragmatic anti-fingerprinting natively inside Omasium (`omasium-shield`, backed by Brave's `adblock-rust` crate) — eliminating Manifest V3 rule limits, Alloy extension-popup fragility, and JS extension overhead while cutting per-tab Chromium RAM and CPU by 15–35%.

---

## 1. Core architecture: one shared Rust engine

Because Omasium is written in Rust and controls **both** the CEF browser host (`CefResourceRequestHandler`, `CefResponseFilter`) and the renderer subprocess (`CefRenderProcessHandler`), blocking runs natively across every process boundary without a browser extension runtime:

- **Single shared `ArcSwap<adblock::Engine>`** across all tabs and windows in `omasium-cef`.
- **Pre-compiled binary `.dat` snapshots:** Filter lists compile off the UI thread into `adblock-rust`'s serialized `.dat` cache (`~/.local/share/omasium/shield/engine.dat`, ~6–12 MiB). Cold launch maps/loads the snapshot in `< 20 ms` — never re-parsing 150k text filter rules at startup.
- **Atomic hot swaps:** Background filter updates (ETag/delta checks every 4–6 hours with SHA-256 integrity checks and zero telemetry) compile a new `Engine` on a worker thread and swap the `ArcSwap` pointer cleanly with zero frame drops.
- **Synergy with [memory.md](memory.md):** Cancelling ad scripts, tracking pixels, and third-party ad iframes *before* Blink parses HTML or V8 compiles JS eliminates V8 heaps, DOM subtrees, and background timers across every open tab.

---

## 2. The six-layer defense pipeline

```text
Navigation / Subresource Request
  │
  ├─ 1. URL Hygiene & Debounce (OnBeforeBrowse / Copy Address)
  │     • $removeparam + curated tracking param stripping (utm_*, fbclid, gclid, msclkid…)
  │     • Bounce-tracker debouncing (l.facebook.com, out.reddit.com → direct destination)
  │     • HTTPS-First upgrade (exempting localhost, LAN IPs, *.local, *.ts.net)
  │
  ├─ 2. Network Engine, $redirect Surrogates & $csp (CEF IO Thread · CefResourceRequestHandler)
  │     • engine.check_network_request() in < 50 µs (lock-free ArcSwap read)
  │     • RV_CANCEL for ad networks, analytics, sendBeacon telemetry, 3p ad iframes
  │     • $redirect surrogates via GetResourceHandler (in-memory 0 ms noopjs, 1x1.gif,
  │       noop-gtag, uBO resource assembler) so checkouts and logins don't break
  │     • $csp header injection on response headers (blocks inline pop-under injections)
  │
  ├─ 3. CNAME Uncloaking (Defeating First-Party Disguised Trackers)
  │     • Bounded async Rust DNS CNAME cache (hickory-resolver) for 3rd-level+ subdomains
  │     • Matches canonical CNAME targets (e.g. metrics.site.com → vendor-tracker.net)
  │       against adblock-rust before sending cookies
  │
  ├─ 4. Pre-Parse Scriptlets (Renderer Subprocess · CefRenderProcessHandler::OnContextCreated)
  │     • Runs BEFORE the site's first <script> executes (OnLoadEnd is too late)
  │     • Full uBO/Brave scriptlets: set-constant, abort-on-property-read,
  │       abort-current-script, json-prune / response-prune (YouTube, Reddit, X, anti-adblock)
  │
  ├─ 5. Zero-Flash Cosmetic + Procedural Filtering + Cookie Banners
  │     • Domain CSS hiding (url_cosmetic_resources) injected at document_start so ad slots
  │       and EU cookie modals (EasyList Cookie / Fanboy Annoyances) never flash
  │     • Incremental generic hiding via hidden_class_id_selectors on DOM mutations
  │       (never dumping a 40k-selector stylesheet into every tab)
  │     • Sandboxed procedural evaluator (:has-text(), :upward(), :matches-css(), :remove())
  │       loaded ONLY on hosts with procedural rules (Sponsored / Promoted feed cards)
  │     • 1-click Element Zapper → appends rule to ~/.config/omasium/shield/custom-filters.txt
  │
  └─ 6. Pragmatic Anti-Fingerprinting (Standard vs. Strict)
        • Standard Chrome Linux User-Agent (never advertise "Omasium/1.0" — avoids
          instant uniqueness and site breakage)
        • Strict 3rd-party cookie & storage partitioning + WebRTC local-IP leak guard
        • Optional per-session subtle Canvas/Audio/WebGL "farbling" (Strict / Private)
```

---

## 2.5 YouTube ad blocking & opt-in SponsorBlock

YouTube requires all layers working together because ad schedules are embedded inside player JSON and hard `ERR_BLOCKED_BY_CLIENT` responses trigger artificial buffering or *"Experiencing interruptions?"* walls:

1. **Player JSON pruning *before* execution:** `CefRenderProcessHandler::OnContextCreated` (`json-prune` / `set-constant`) paired with `CefResponseFilter` strips `adPlacements`, `playerAds`, and `adSlots` from `/youtubei/v1/player` and `ytInitialPlayerResponse` before YouTube's player parses them.
2. **`200 OK` `$redirect` surrogates:** Ad/telemetry requests (`doubleclick.net`, `/api/stats/ads`, `pagead/*`) resolve to in-memory 0 ms no-op stubs so player integrity checks see clean `200 OK` replies.
3. **Rapid Quick-Fix swaps:** Background ETag fetches of `uBlock Quick Fixes` + `Brave Unbreak` every 4–6 hours hot-swap `ArcSwap<Engine>` atomically whenever YouTube rotates player obfuscation — no browser binary update required.
4. **SSAI & opt-in SponsorBlock:** Server-Side Ad Injection (SSAI) mitigations ride on rapid Quick-Fix playback-skip scriptlets. Separately, opt-in **SponsorBlock** (`shield.sponsorblock = true`) queries segment timestamps using only a **privacy-preserving 4-character SHA-256 prefix** of the video ID, auto-skipping sponsor reads/intros/self-promo and feeding segment ranges directly into the [YouTube VideoLens](lenses.md#3-flagship-example-youtube-videolens) scrubber bar.

---

## 3. Quiet UX (fits Omasium's minimal top bar)

- **Zero permanent top-bar clutter:** Never add a noisy red blocked-count badge to the 30 px top chrome bar ([right-panel.md](right-panel.md)).
- **Control inside `About`:** Opening the Right Panel's **`About`** tab shows a tight Shield row (`Shield: Standard · 14 blocked`) with:
  - 3-way per-host posture: **`Standard` | `Strict` | `Off`** (changing posture reloads the tab immediately and persists the host override in SQLite, synced via [sync.md](sync.md)).
  - Expandable live blocked log listing each blocked host, resource type, and matched rule — with 1-click **`Allow host`** and **`Copy log to Agent`** (useful when debugging a broken site).
- **Visible lowered-shield reminder:** When Shield is explicitly set to **`Off`** on the current site, the top address pill displays a single subtle muted cracked-shield indicator so you never forget protections are lowered on that host.
- **1-click Element Zapper (`> Zap element`):** Palette/CLI action enters hover-highlight picker mode; clicking any element appends its cosmetic selector cleanly to `~/.config/omasium/shield/custom-filters.txt`, hot-reloads the custom layer immediately, and supports one-step undo.

---

## 4. Filter lists, custom rules & privacy-preserving updates

- **Default curated lists (enabled in `standard`):**
  1. `easylist` — core ad blocking
  2. `easyprivacy` — tracker & analytics blocking
  3. `ublock-filters` + `ublock-quick-fixes` — modern anti-adblock & video/social fixes
  4. `brave-unbreak` — site-compatibility overrides
  5. `fanboy-cookie` (or `easylist-cookie`) — cookie-consent banner elimination (`cookie_banners = true`)
- **User custom rules & site cosmetics:**
  - Plain UTF-8 file at `~/.config/omasium/shield/custom-filters.txt` (standard ABP/uBO syntax, synced across machines via [sync.md](sync.md)).
  - Reuses the same `custom-filters.txt` layer for Element Zapper rules and user allowlists (`@@||example.com^`).
- **Update hygiene:** Fetches filter list updates over HTTPS using `If-None-Match` (ETag) with zero cookies, zero unique client IDs, and SHA-256 verification when manifests provide checksums. Updates can be paused or manually triggered via CLI.

---

## 5. CLI & Lua configuration

Every Shield control is exposed through the shared action catalog ([cli.md](cli.md)) and [config.lua](configuration.md):

```sh
# Inspect & toggle per tab or host
omasium shield status --tab t12 --json
omasium shield set --host bank.example.com --mode off|standard|strict
omasium shield allow --host cdn.example.com --on app.example.com

# Filter lists & custom element zapper
omasium shield lists list --json
omasium shield lists update
omasium shield zap --tab t12 --selector ".sidebar-promo"
omasium shield custom path
```

```lua
-- ~/.config/omasium/config.lua
return {
  shield = {
    mode = "standard",        -- "off" | "standard" | "strict"
    cookie_banners = true,    -- hide/dismiss cookie consent modals
    cname_uncloak = true,     -- bounded async CNAME tracker check
    debounce = true,          -- bypass redirect bounce trackers
    strip_params = true,      -- strip tracking query parameters
    https_upgrade = true,     -- upgrade http -> https (exempts localhost/LAN/*.local/*.ts.net)
    lists = {
      "easylist",
      "easyprivacy",
      "ublock-filters",
      "ublock-quick-fixes",
      "brave-unbreak",
      "fanboy-cookie",
    },
    custom_filters = "~/.config/omasium/shield/custom-filters.txt",
  },
  sites = {
    ["bank.example.com"] = { shield = "off" },
    ["news.example.com"] = { shield = "strict" },
  },
}
```

---

## 6. Verification & release gates

Before marking `omasium-shield` ready for daily use:

1. **Performance & RAM microbenchmarks:**
   - `check_network_request` p99 `< 0.15 ms` on the IO thread.
   - Cold `.dat` snapshot load `< 20 ms`; shared `Engine` RSS `≤ 14 MiB` across 50 open tabs.
   - Background list rebuild + `ArcSwap` swap causes 0 dropped UI frames.
2. **Real-world RAM delta (tied to [memory.md](memory.md)):**
   - Open 15 heavy news/media/social tabs with Shield `off` vs. `standard` → target **`≥ 20%` total RSS reduction**.
3. **Blocking & anti-adblock matrix:**
   - Ad-free YouTube playback with zero anti-adblock modal.
   - Zero visible EU cookie banners across top 20 European news & documentation sites.
   - CNAME-cloaked third-party tracker test blocked cleanly; bounce-tracker redirect bypassed without hitting intermediary host; UTM/fbclid params stripped on navigation and `Copy address`.
4. **Zero-breakage compatibility:**
   - Stripe checkout, GitHub, OAuth/SSO popups, passkey sign-in, and interactive canvas apps (Figma/Excalidraw) pass without errors in `standard` mode.
   - Toggling `Shield: Off` in `About` (or `omasium shield set --mode off`) reloads cleanly with all rules bypassed and persists across restarts.
