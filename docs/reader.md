# Omasium Reader Mode, Markdown Extraction and Reading List

16 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Feature tree](features.md) · [Memory architecture](memory.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Decisions](decisions.md) · [Reader mockup](../mockups/reader.html)

**Goal.** Give Omasium a Safari-grade native reading view, a best-in-class DOM-to-Markdown converter, one-chord **Copy as Markdown**, and a plain-text local **Reading List** — all powered by a single pure-Rust extraction pipeline (`omasium-extract`) shared with the `omasium` CLI and tab lending.

---

## 1. One extraction pipeline, five surfaces

Most browsers treat Reader View as an injected JavaScript overlay inside a webview, leave "Copy as Markdown" to fragile extensions, and rely on a third scraper for automation. Omasium already requires high-fidelity Markdown extraction for `omasium read <tab> --format markdown` ([cli.md](cli.md)), **Lend this tab** (`Ctrl+Shift+S`), and opt-in FTS5 history excerpts ([plan.md](plan.md)).

Unifying all five surfaces on one Rust crate (`omasium-extract`) keeps behavior predictable, testable without a display, and consistent across human and automation workflows:

```text
Live CEF tab (post-JS DOM + computed style + AXTree + selection Range)
                                │
                 ┌──────────────▼──────────────┐
                 │  omasium-extract (pure Rust) │
                 │  1. Visibility & frame prune │
                 │  2. Article / full extractor │
                 │  3. Site-shape adapters      │
                 │  4. Typed AST → GFM emitter  │
                 └──────────────┬──────────────┘
       ┌─────────────┬──────────┼──────────┬─────────────┐
       ▼             ▼          ▼          ▼             ▼
  GPUI Reader    Copy as    Reading    omasium read   Lend this tab
  Mode (native)  Markdown    List     (--format md)   (Ctrl+Shift+S)
  + freeze CEF   (page/sel) (.md+FTS5) (CLI / MCP)    (preview/loan)
```

| Surface | User action / command | Output & behavior |
| --- | --- | --- |
| **Native Reader Mode** | `Ctrl+Alt+R` or origin-strip glyph | Renders the extracted Document AST natively in GPUI with Omarchy’s active theme and fonts. Can switch live between **Rendered**, **Raw Markdown**, and **Live page**, and between **Article** and **Full** modes. |
| **Copy as Markdown** | `Ctrl+Shift+M` | Copies the active selection as clean GFM if text is highlighted; otherwise copies the extracted article (or full page via palette/CLI). |
| **Reading List** | `Ctrl+Shift+D` (save) · `Ctrl+Shift+L` (open) | Writes canonical `.md` + YAML frontmatter (+ optional local image assets) to a user-owned folder, indexes it in SQLite FTS5, and opens offline directly in GPUI Reader Mode with **0 Chromium renderers**. |
| **CLI & automation** | `omasium read <tab> --format markdown` | Uses the exact same extractor and visibility rules, returning clean, low-token Markdown with explicit extraction diagnostics and omitted-frame markers. |
| **Lend this tab** | `Ctrl+Shift+S` | Uses the same AST and selection Range extractor so human previews and 10-minute live loans deliver readable code blocks, tables, and prose rather than flat text dumps. |

---

## 2. World-class DOM-to-Markdown pipeline (`omasium-extract`)

Naive `Readability.js` + `Turndown` pipelines break on the exact pages developers read daily: GitHub PR diffs with line-number gutters, documentation sites with copy buttons inside code blocks, KaTeX/MathJax equations, HTML layout tables, single-page apps, and nested discussion threads.

`omasium-extract` runs in four deterministic stages with zero network calls and zero cloud LLM dependencies.

### Stage 1 · Live rendered DOM + computed-style + AX snapshot

Because Omasium hosts Chromium via CEF, extraction reads the **live, post-JavaScript, styled document** rather than re-fetching raw HTML:

- **SPAs & authenticated pages work immediately:** Internal docs, private GitHub repositories, Linear issues, and T3 pages extract directly from the displayed view without making a second request or handling cookies separately.
- **Computed-style visibility pruning:** Before conversion, the CEF snapshot strips nodes with `display: none`, `visibility: hidden`, `opacity: 0`, `aria-hidden="true"`, zero-area bounding boxes, offscreen skip links, and overlay/cookie-consent dialogs (`role="dialog"` / fixed full-viewport backdrops outside `<main>`). This removes visual clutter for humans and eliminates hidden prompt-injection payloads for external CLI reads.
- **Shadow DOM & frame honesty:** Open shadow roots and same-origin iframes are traversed in document order. Cross-origin frames are never silently flattened into the host document; they emit an explicit diagnostic marker (matching the origin contract in [plan.md](plan.md#default-contract-for-external-agents)).
- **Selection-aware Range extraction:** When the user has an active selection, the bridge captures the `Range` fragment *plus* its semantic ancestor chain (`<pre><code>`, `<table>`, `<ul>/<ol>`, `<blockquote>`) so copying three lines of a code block or four rows of a table still emits valid fenced code or GFM table Markdown.

### Stage 2 · Hybrid content extraction (`article` vs `full` vs `selection`)

Every extraction specifies one of three scopes:

| Scope | Default surface | Behavior |
| --- | --- | --- |
| `article` | Reader Mode, Reading List, Copy Markdown (no selection) | Isolates the primary reading body and metadata (`title`, `byline`, `published`, `canonical_url`, `site_name`, `lang`, `word_count`). Strips navbars, sidebars, footers, newsletter boxes, share bars, and related-link grids. |
| `full` | CLI default on web apps; one-click toggle in Reader Mode | Keeps all visible landmarks and content in reading order while still dropping hidden nodes and converting cleanly to GFM. |
| `selection` | Copy Markdown (when text is selected), Lend this tab | Extracts only the selected DOM Range with intact structural wrappers. |

**Extraction order in `article` mode:**

1. **Metadata harvest:** Collect structured metadata in priority order: JSON-LD (`Article`, `BlogPosting`, `TechArticle`, `NewsArticle`), OpenGraph / Dublin Core / `<meta>` tags, `<time datetime>`, `<link rel="canonical">`, and the primary `<h1>`.
2. **Site-shape adapters (declarative + Lua-extensible):** Small, transparent rules for recurring high-value page shapes where generic scoring loses structure:
   - **Code forges (GitHub / GitLab / Forgejo):** PR/Issue descriptions, review comments, READMEs, and diffs — preserve file paths, hunk headers, and syntax languages while stripping line-number columns (`td.blob-num`), file-tree sidebars, and UI chrome.
   - **Technical documentation (Rustdoc, MDN, Docusaurus, Sphinx, VitePress, Qt Docs):** Remove left nav trees, right "On this page" TOCs, edit-on-GitHub footers, and copy-code buttons; preserve signature blocks, property tables, and admonition callouts.
   - **Threaded discussions (Hacker News, Lobsters, Reddit, Discourse):** Preserve comment hierarchy as clean nested blockquotes or indented items with author + timestamp instead of Readability dropping comment bodies.
   - **Reference & academic (Wikipedia, ArXiv / HTML papers):** Strip `[edit]` buttons, navigation boxes, and reference-backlink clutter; retain footnotes and math annotations.
3. **General Rust scoring engine:** Inspired by Mozilla Readability, Defuddle, and Trafilatura heuristics — scores candidate subtrees by semantic landmarks (`<article>`, `<main>`, `[role="main"]`), paragraph text density, punctuation cadence, link-to-text ratio, heading continuity, and negative class/ID boilerplate signals (ads, subscribe prompts, social widgets, cookie notices).
4. **Honest confidence & diagnostics:** Returns an `ExtractionReport` (`mode`, `adapter`, `confidence: high | medium | low`, `stripped_nodes`, `omitted_cross_origin_frames`, `word_count`, `reading_minutes`). Pages with `low` confidence (e.g., interactive maps or dashboards) do not auto-enable Reader Mode and show a clear notice if forced, offering one-click switch to `full` mode.

### Stage 3 · Typed Document AST → canonical GFM emitter

`omasium-extract` parses into a typed Rust AST (`Document`, `Block`, `Inline`) before rendering Markdown or feeding GPUI directly. The GPUI Reader view renders from this **same AST** (not by re-parsing Markdown HTML), guaranteeing zero drift between what you read and what you copy or save.

| Element | World-class handling |
| --- | --- |
| **Code blocks** | Detect language from `class="language-*"`, `data-lang`, Prism, Shiki, highlight.js, or GitHub blob headers. Strip line-number gutters (`.line-numbers-rows`, `td.blob-num`, `user-select: none` line-num spans) and embedded `"Copy"`/`"Copied"` buttons. Choose a fence longer than any internal backtick run (e.g. ```` ```` ```` if the body contains ```` ``` ````). Preserve exact indentation. |
| **Tables** | Classify `<table>` as **data table** vs **layout table** (single-column wrappers, nested block-heavy divs, `role="presentation"`). Emit aligned GFM pipe tables for real data (converting inline line breaks to `<br>` and normalizing simple `colspan` cells); unwrap layout tables into normal blocks so they never become broken pipe soup. |
| **Math** | Extract source TeX from KaTeX (`<annotation encoding="application/x-tex">`), MathJax (`<script type="math/tex">`, `data-latex`, `mjx-assistive-mml`), and `<math alttext="…">` into clean `$…$` and `$$…$$` instead of flattened span gibberish. |
| **Admonitions & blockquotes** | Map GitHub, Docusaurus, MDN, Rustdoc, and Sphinx callouts into canonical GFM alerts (`> [!NOTE]`, `> [!TIP]`, `> [!IMPORTANT]`, `> [!WARNING]`, `> [!CAUTION]`). Preserve nested quotes cleanly. |
| **Links, images & figures** | Resolve relative `href`/`src` against `document.baseURI` and pick the best candidate from `srcset` / `data-src` lazy-loaded images. Strip known tracking parameters (`utm_*`, `fbclid`, `gclid`, `mc_*`, matching Omasium’s history cleaner). Pair `<figure>` + `<figcaption>` into clean image + italicized caption. Preserve heading anchor IDs for TOC navigation. |
| **Lists, tasks & footnotes** | Preserve ordered start indices, nested list indentation, GFM checkboxes (`- [x]` / `- [ ]`), definition lists (`<dl>`), and footnote references (`[^1]`). |
| **Escaping & whitespace** | Escape Markdown metacharacters only where CommonMark would misparse them (never noisy over-escaping like `foo\_bar\_baz`). Normalize blank lines, collapse duplicate spaces outside `<pre>`, and trim trailing whitespace. |

### Stage 4 · Frontmatter and security hygiene

- **Canonical YAML frontmatter** (always emitted for Reading List saves; configurable on Copy as Markdown):
  ```yaml
  ---
  id: rl_01jf8k4m2p
  title: "Zero-Copy DMA-BUF Composition on Wayland"
  url: "https://wayland.freedesktop.org/notes/dmabuf-zero-copy"
  canonical_url: "https://wayland.freedesktop.org/notes/dmabuf-zero-copy"
  site: "wayland.freedesktop.org"
  author: "Elena Lindqvist"
  published: "2026-12-12"
  saved_at: "2026-12-16T10:42:00Z"
  status: unread
  reading_minutes: 6
  words: 1240
  extraction: "article (adapter: tech-blog)"
  assets: local
  tags: [wayland, graphics, dmabuf]
  ---
  ```
- **Trusted separation:** Untrusted extracted Markdown never injects raw HTML or executable directives into GPUI chrome. When rendering saved or extracted documents in GPUI, raw HTML blocks are escaped or shown verbatim as code rather than evaluated.

---

## 3. Native GPUI Reader Mode

Reader Mode is drawn **natively by GPUI**, not as a styled HTML document inside Chromium.

### Visual and interaction contract

- **Omarchy-native appearance:** Reads the active `colors.toml`, `shell.toml`, and Fontconfig fonts ([configuration.md](configuration.md#configuration-model)). Switching between Gruvbox Dark, Flexoki Light, and Tokyo Night updates the Reader surface live with zero page reload.
- **Typography & measure:** Centered reading column (`68ch` default, adjustable between `56ch` and `84ch`), crisp native HiDPI text at 1×/1.25×/2×, configurable body font size (`[` / `]` or `Ctrl+=`/`-`) and sans/serif toggle, syntax-highlighted fenced code blocks, clean border-ruled tables, and themed alert blocks.
- **Persistent site identity:** Follows [decisions.md](decisions.md#owner-decisions) — the host remains visible in the rail and folded strip. A compact browser-owned **Reader strip** sits below the folded strip (never inside untrusted content) with:
  - Segmented view switch: **Reader** · **Markdown** · **Live page**
  - Extraction switch: **Article** · **Full**
  - Quick actions: **Copy Markdown** (`Ctrl+Shift+M`), **Save to Reading List** (`Ctrl+Shift+D`), and **Reading list** (`Ctrl+Shift+L`)
- **Inspector becomes an Article Outline (`Ctrl+Shift+.`):**
  - Clickable **Table of Contents** generated from the document’s headings with active-section tracking
  - **Extraction summary:** adapter used, word count, reading time, stripped boilerplate count, and any omitted cross-origin frames
  - **Engine & RAM status:** live indicator showing when the backing Chromium view is frozen (or `0 Chromium tabs` for an offline Reading List file)
  - **Quick export & save:** Copy Markdown (with optional frontmatter toggle), Save/Open local `.md` file, or open original URL in live Chromium

### RAM synergy with `docs/memory.md`

Native GPUI Reader Mode pairs directly with Omasium’s [tiered tab lifecycle](memory.md#2-tiered-tab-lifecycle-state-machine):

1. When the user activates Reader Mode (`Ctrl+Alt+R`), `omasium-extract` captures the Document AST in memory (~50–250 KiB) and GPUI takes over painting.
2. Immediately, the engine calls `CefBrowserHost::WasHidden(true)` and releases the window’s active GPU/DMA-BUF surface for that tab.
3. After a short configurable grace period (`reader.freeze_tab_after_ms = 5000`), if the underlying tab has no active exemption (unsaved draft, active audio/WebRTC, download, active CLI grant, or live loan), `omasium-core` transitions the backing Chromium view to **`T3: Frozen`** (`Page.setWebLifecycleState("frozen")`).
4. Toggling back to **Live page** (`Ctrl+Alt+R`) thaws the tab in <80 ms with exact DOM and scroll position intact.
5. Opening an article from the **Reading List** skips Chromium entirely — GPUI renders the local `.md` file directly with **0 renderer processes and <5 ms open latency**.

---

## 4. Copy as Markdown

- **Default chord:** `Ctrl+Shift+M` (also available in the `Ctrl+K` / `Ctrl+Shift+P` palette, right-click context menu, Reader strip, and CLI).
- **Context-sensitive:**
  - **Text selected** (on a live page or inside Reader Mode) → extracts and copies **only the selected Range** as clean GFM Markdown.
  - **No selection** → copies the extracted article (`article` mode). A palette/CLI action (`Copy full page as Markdown`) copies `full` mode.
- **Header format (`reader.copy_format` in `config.lua`):**
  - `"source_header"` *(default)* — `# Title` + `Source: <url>` + blank line + body
  - `"frontmatter"` — full YAML frontmatter + body
  - `"body"` — pure Markdown body only (always used for partial selections unless overridden)
- **Feedback:** Quiet status toast (`Copied Markdown · 1,240 words` or `Copied selection as Markdown · 84 words`) without moving focus out of the page.

---

## 5. Plain-text local Reading List

Saved articles belong to the user as **ordinary Markdown files on disk**, indexed by Omasium’s existing SQLite FTS5 store for instant recall.

### Storage layout

```text
~/.local/share/omasium/reading-list/      # configurable via reading_list.dir (e.g. ~/Notes/reading)
├── 2026-12-16-zero-copy-dmabuf-wayland.md
├── 2026-12-15-hyprland-monitor-hotplug.md
└── assets/
    └── 2026-12-16-zero-copy-dmabuf-wayland/
        ├── fig-1-dmabuf-pipeline.png
        └── fig-2-sync-timeline.svg
```

- **Zero lock-in:** Point `reading_list.dir` at an Obsidian vault, an Omawrite directory, `~/Notes/reading`, or a Git repository. Files use standard UTF-8 Markdown + YAML frontmatter and remain cleanly editable in any text editor.
- **Separate reading-state index (SQLite + FTS5):** Scroll progress (`scroll_pct`), last-opened timestamp, and FTS5 tokens live in Omasium’s SQLite database rather than rewriting `.md` files on every scroll event — keeping Git diffs and file watchers quiet. A lightweight directory watcher re-indexes external edits or deletions automatically.
- **Offline image assets (`reading_list.assets`):**
  - `"local"` *(default)* — saves referenced images up to a bounded budget (e.g., 16 MiB total / 5 MiB per image, 10 s timeout) into `assets/<slug>/` using sanitized filenames and rewrites Markdown links to relative paths. Image fetches come from the browser cache where available and never forward credentials across unrelated origins.
  - `"remote"` — keeps resolved HTTPS image URLs; writes only the `.md` file.
  - `"none"` — strips images to `[Image: alt]` placeholders for minimal text archives.
- **Status lifecycle:** `unread` → `reading` (automatically set once scrolled past 10% or manually toggled) → `archived`. All items remain searchable in `Ctrl+K`, `Ctrl+H` (Memory), and `Ctrl+Shift+L` (Reading List).
- **Privacy & agent boundaries:**
  - Saving from a **Private window** shows an explicit confirmation (`Save from Private window to disk?`) and omits profile/workspace metadata in frontmatter.
  - External CLI agents have **no access** to the Reading List unless granted an explicit scoped read permission (matching the history boundary in [plan.md](plan.md#default-contract-for-external-agents)). Because saved items are plain `.md` files, the owner can always hand a specific path to T3 or another tool deliberately.

---

## 6. Actions, CLI, shortcuts and Lua configuration

Every Reader and Reading List control registers once in `omasium-protocol` so the UI, keyboard map, command palette, CLI, Lua commands, and optional MCP adapter stay in sync ([cli.md](cli.md)).

### Direct shortcuts

Follows [plan.md](plan.md#direct-keys): no prefix key, no `Alt+letter` reserved in ordinary page input, and `Ctrl+Space` stays untouched.

| Keys | Action ID | Result |
| --- | --- | --- |
| `Ctrl+Alt+R` | `reader.toggle` | Toggle native GPUI Reader Mode for the focused tab. |
| `Ctrl+Shift+M` | `page.copy_markdown` | Copy active selection or extracted article as GFM Markdown. |
| `Ctrl+Shift+D` | `reading_list.save` | Save current page as Markdown to the Reading List. |
| `Ctrl+Shift+L` | `reading_list.open` | Open the local Reading List (`omasium://reading-list`). |
| `Ctrl+Alt+M` *(in Reader)* | `reader.view` | Switch between Rendered Reader view and Raw Markdown view. |
| `[` / `]` *(in Reader)* | `reader.font_size` | Decrease / increase Reader typography size. |

### Action catalog and CLI

```sh
# Toggle Reader Mode or inspect extraction from the terminal
omasium call reader.toggle --tab t12
omasium call reader.view --tab t12 --view markdown
omasium call reader.mode --tab t12 --mode full

# Copy or stream Markdown using the shared extractor
omasium call page.copy_markdown --tab t12 --selection
omasium read t12 --format markdown --mode article --json

# Manage the local plain-text Reading List
omasium reading-list save t12 --assets local --tags wayland,gpui --json
omasium reading-list list --status unread --json
omasium reading-list search "dma-buf" --json
omasium reading-list status rl_01jf8k4m2p archived
omasium reading-list open rl_01jf8k4m2p
omasium reading-list path rl_01jf8k4m2p
```

| Action ID | Target | Permission class | Notes |
| --- | --- | --- | --- |
| `reader.toggle` | Tab | Owner UI / Owner CLI | Switches tab between live Chromium view and GPUI Reader Mode. |
| `reader.view` | Tab | Owner UI / Owner CLI | `rendered` \| `markdown` \| `live`. |
| `reader.mode` | Tab | Owner UI / Owner CLI | `article` \| `full`. |
| `page.copy_markdown` | Tab | Owner UI / Owner CLI | Writes to clipboard; accepts `scope = auto \| selection \| article \| full`. |
| `page.extract_markdown` | Tab | Tab read grant (CLI) | Powers `omasium read <tab> --format markdown`; returns Markdown + `ExtractionReport`. |
| `reading_list.save` | Tab | Owner UI / Owner CLI | Writes `.md` + optional assets; prompts on Private windows. |
| `reading_list.list` / `search` / `open` / `status` / `delete` | Local store | Owner (separate grant for external CLI) | Operates on the local `.md` directory and SQLite FTS5 index. |

### Lua configuration (`~/.config/omasium/config.lua`)

All fields are optional; Omasium works with sensible defaults and no configuration file ([configuration.md](configuration.md)).

```lua
return {
  reader = {
    measure = "68ch",             -- "56ch" .. "84ch"
    font_size = 16,               -- px
    font_family = "sans",         -- "sans" | "serif"
    default_mode = "article",     -- "article" | "full"
    copy_format = "source_header",-- "source_header" | "frontmatter" | "body"
    freeze_tab_after_ms = 5000,   -- 0 disables freezing while in Reader Mode
    strip_tracking_params = true,
  },

  reading_list = {
    dir = "~/.local/share/omasium/reading-list", -- e.g. "~/Notes/reading"
    filename = "{date}-{slug}.md",
    assets = "local",             -- "local" | "remote" | "none"
    max_assets_mb = 16,
    open_in_reader = true,        -- open saved .md directly in GPUI (0 Chromium tabs)
  },

  sites = {
    ["lwn.net"] = {
      reader = { auto = true },
    },
    ["docs.rs"] = {
      reader = { strip = { ".sidebar", ".src-link" } },
    },
  },
}
```

---

## 7. Benchmark corpus and verification gates

"World-class" is verified empirically, not assumed. `omasium-extract` ships with an offline golden benchmark suite under `crates/omasium-extract/tests/corpus/` that runs inside `cargo test --locked --workspace` with no display and no network:

| Fixture category | What the test asserts |
| --- | --- |
| **GitHub PR & diff** | Preserves PR metadata, review threads, file paths, and `+`/`−` code blocks; strips line-number gutters, nav header, and reaction pickers. |
| **Rustdoc / MDN / Docusaurus** | Preserves signatures, language-tagged fenced blocks, callouts (`> [!NOTE]`), and property tables; strips sidebars and `"Copy"` button text. |
| **Long technical blog** | Extracts title, author, date, headings, figures + captions, and footnotes; strips newsletter modals, cookie banners, and "Related posts". |
| **Math & papers (KaTeX / MathJax)** | Emits valid `$…$` and `$$…$$` TeX from annotations; zero duplicated assistive MathML gibberish. |
| **Complex & layout tables** | Data tables render valid aligned GFM; email/HN layout tables unwrap cleanly without broken pipes. |
| **Threaded discussion (HN / forum)** | Retains nested comment hierarchy, authors, and quoted replies. |
| **Nested backticks & escaping** | Code containing ```` ``` ```` uses ```` ```` ```` fences; identifiers like `memory_reclaim_v2` are not over-escaped. |
| **Adversarial hidden text** | `display:none`, `opacity:0`, `aria-hidden`, and 1×1 white-on-white prompt-injection spans are stripped completely. |
| **Selection Range slices** | Selecting mid-code-block, mid-list, or 3 table rows emits self-contained valid Markdown. |
| **Performance budget** | 500 KiB DOM snapshot converts to AST + GFM in **<15 ms** in release builds (<60 ms debug) on Asahi M1 Pro with bounded peak heap (<16 MiB). |

---

## 8. Phased roadmap integration

| Phase | Deliverable |
| --- | --- |
| **Phase 4** *(parallelizable now)* | Create pure-Rust `omasium-extract` crate (HTML/DOM-snapshot → Document AST → GFM emitter), golden corpus tests, action IDs in `omasium-protocol`, Lua config schema in `omasium-config`, and Reading List SQLite FTS5 tables in `omasium-store`. |
| **Phase 5 · Browsing alpha** | Add the live CEF DOM + computed-style + Range snapshot bridge; ship **Native GPUI Reader Mode** (`Ctrl+Alt+R`), **Copy as Markdown** (`Ctrl+Shift+M`), and **Save/Open Reading List** (`Ctrl+Shift+D` / `Ctrl+Shift+L`) as the first-release saved-pages workflow. |
| **Phase 8 · History & daily use** | Unify Reading List items into `Ctrl+K` / `Ctrl+H` local FTS5 search, connect Reader Mode tab freezing to [memory.md](memory.md), and add offline image asset caching + folder watcher. |
| **Phase 9 · Programmable browser** | Expose `omasium read <tab> --format markdown`, `omasium reading-list …`, and `ExtractionReport` JSON diagnostics through the CLI catalog. |
| **Phase 11 · Sharing & private steps** | Reuse the Range + AST extractor inside **Lend this tab** previews and 10-minute region-bound loans so agents receive spotless Markdown instead of noisy text. |
