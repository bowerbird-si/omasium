# Omasium Lenses: Interactive Native GPUI Site Views

17 December 2026 · [Product plan](plan.md) · [Decisions](decisions.md) · [Reader & Reading List](reader.md) · [Native Rust Shield](shield.md) · [Right panel](right-panel.md) · [Sync](sync.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [YouTube Lens mockup](../mockups/lens-youtube.html)

**Goal.** Generalize Reader Mode (`Ctrl+Alt+R`) from static articles into **Omasium Lenses** — calm, native Omarchy-themed GPUI interfaces rendered on top of a **live behind-the-scenes CEF tab**. Websites keep their real signed-in session, cookies, passkeys, hardware video decoding, and mutations underneath, while Omasium strips ads, Shorts, algorithmic clutter, and inconsistent web chrome.

---

## 1. Core architecture: live CEF underneath, native GPUI on top

Third-party alternative frontends (Invidious, NewPipe, Redlib, Nitter) break constantly because they reverse-engineer private APIs, auth tokens, and video stream ciphers (such as YouTube PO-tokens / SABR). Omasium avoids that trap completely:

- **Real CEF tab stays live behind the scenes:** Your signed-in `Main` or `Studio` cookies, watch history, subscriptions, likes, passkeys, CSRF tokens, and hardware-accelerated MSE/DRM video decoding stay 100% authentic inside CEF.
- **Zero-copy media viewport mount (for video sites):** In `VideoLens`, the `<video>` element itself is rendered directly by CEF's Phase 2 zero-copy DMA-BUF surface (full-viewport video mode) mounted cleanly into the GPUI frame — never re-encoding or extracting raw stream URLs.
- **Native GPUI renders everything around it:** Typography, layout, scrubber controls, thread trees, actions, and Right Panel integration all inherit the active Omarchy theme live (`colors.toml`, `shell.toml`, fontconfig, Hyprland rounding).
- **Zero-reload 1-chord escape hatch (`Ctrl+Alt+R`):** Pressing `Ctrl+Alt+R` toggles seamlessly between the active Lens and the underlying live CEF page with **zero reload and zero lost video timestamp, scroll position, or form draft**.

---

## 2. Two-layer maintainability: 5 GPUI templates + thin Lua adapters

Hardcoding dozens of site scrapers inside Omasium's Rust binary would break every week when sites rename CSS classes. Lenses split cleanly into a stable Rust core and hot-updatable Lua adapters:

### Five reusable native GPUI Lens Templates
| Template | Target sites | Native GPUI capabilities |
| --- | --- | --- |
| **`ArticleLens`** *(1.0)* | Articles, essays, blogs | Pure `omasium-extract` Markdown ([reader.md](reader.md)), synced `About` TOC outline, Reading List save. |
| **`VideoLens`** *(v1.1)* | YouTube, Twitch, Vimeo, PeerTube | Mounted zero-copy CEF `<video>` surface, Omarchy scrubber with chapter ticks & SponsorBlock segments, real signed-in actions, `About` Chapters + clickable Transcript, Hyprland PiP. |
| **`ThreadLens`** *(v1.1)* | Hacker News, Lobsters, Reddit, GitHub Issues | Blazing-fast collapsible comment tree, Vim `j`/`k`/`c` navigation, zero promoted posts, clean inline replies wired to CEF. |
| **`DocsLens`** *(v1.1)* | Rustdoc, MDN, Qt Docs, mdBook | Crisp Omarchy docs layout, synced `About` outline, 1-click code copy & `Send to Agent`. |
| **`FeedLens`** *(v1.1)* | X, Bluesky, Substack, RSS-like streams | Calm chronological stream, zero algorithmic sidebars or engagement bait. |

### Thin, hot-updatable Lua Site Adapters
- Adapters live as plain-text Lua modules (`~/.config/omasium/lenses/<host>.lua`, plus a curated community lens pack updated on ETag like filter lists — zero browser binary rebuilds when a site updates its DOM).
- Adapters execute in Omasium's sandboxed Lua VM with typed bindings to the tab's DOM/ARIA bridge (`page.video`, `page.json`, `page.aria`, `page.click_aria`, `page.fill_aria`, `page.observe`) — no shell, network, or arbitrary filesystem access.
- **Graceful degradation:** If a non-critical selector misses (e.g., `like_count` or `comments`), GPUI hides just that slot and logs a diagnostic warning rather than failing the Lens. Only a failed `<video>` mount triggers automatic fallback to raw CEF.
- **Syncable & self-healing:** User adapters sync across devices via [sync.md](sync.md). If YouTube tweaks a selector on Tuesday, the Right Panel's embedded `Agent` tab (`omarchy agent --inline`, [right-panel.md](right-panel.md#25-embedded-omarchy-default-agent-agent-tab)) can inspect the live DOM and patch `~/.config/omasium/lenses/youtube.lua` in seconds.

---

## 3. Flagship example: YouTube `VideoLens`

```text
┌─────────────────────────────────────────────────────────────────────────┐
│ ◧  shell ▾    🔒 youtube.com/watch?v=…  [Lens: YouTube]             ◨• │
├────────────┬────────────────────────────────────────┬───────────────────┤
│ tabs       │ ┌────────────────────────────────────┐ │ About Note … Agnt │
│            │ │  REAL CEF <video> DMA-BUF SURFACE  │ │ ───────────────── │
│            │ │  (hardware AV1/VP9, 0-copy, DRM,   │ │ Chapters          │
│            │ │   real Google account & quality)   │ │  00:00 Intro      │
│            │ └────────────────────────────────────┘ │  02:14 DMA-BUF    │
│            │ ▶ ━━━━●━━━━[SPONSOR]━━━━━━━━━ 14:22   │  08:40 Benchmarks │
│            │   1.25×   CC   PiP   Theater   Full    │ ───────────────── │
│            │                                        │ Transcript (CtrlF)│
│            │ Wayland Zero-Copy Explained            │ 02:14 "When CEF…" │
│            │ Channel · [Subscribe] [👍 4.2k] [Save]  │ [Copy .md → Note] │
│            │ ▸ Description   ▸ Comments (collapsed) │                   │
└────────────┴────────────────────────────────────────┴───────────────────┘
```

---

## 4. Reference mature adapter: `~/.config/omasium/lenses/youtube.lua`

```lua
-- ~/.config/omasium/lenses/youtube.lua
-- Mature Omasium VideoLens adapter for YouTube watch pages.
-- Runs in Omasium's sandboxed Lua runtime; drives the real signed-in CEF tab underneath.

local lens = require("omasium.lens")
local sb   = require("omasium.sponsorblock")

local function video_id_from(url)
  return url:match("[?&]v=([%w%-_]+)") or url:match("youtu%.be/([%w%-_]+)")
end

local function parse_desc_chapters(desc)
  local out = {}
  if not desc then return out end
  for ts, label in desc:gmatch("(%d+:%d[%d:]*)%s+([^\n]+)") do
    local parts = {}
    for n in ts:gmatch("%d+") do parts[#parts + 1] = tonumber(n) end
    local sec = (#parts == 3)
      and (parts[1] * 3600 + parts[2] * 60 + parts[3])
      or  (parts[1] * 60 + parts[2])
    out[#out + 1] = { start_sec = sec, title = label:gsub("^%-%s*", "") }
  end
  return out
end

return lens.define({
  id = "youtube",
  version = "1.4.0",
  template = "video",
  min_omasium = "1.1.0",

  matches = {
    "https://www.youtube.com/watch*",
    "https://m.youtube.com/watch*",
    "https://youtu.be/*",
  },
  exclude = {
    "https://studio.youtube.com/*",
  },

  -- User-tunable options (overridable in ~/.config/omasium/config.lua)
  defaults = {
    comments = "collapsed",       -- "collapsed" | "hidden" | "expanded"
    up_next = false,              -- hide algorithmic recommendations by default
    sponsorblock = { "sponsor", "selfpromo", "intro", "interaction" },
    default_rate = 1.0,
    auto_pip_on_tab_switch = true,
  },

  -- 1. Mount real CEF <video> cleanly into GPUI's zero-copy DMA-BUF viewport
  mount = {
    video_selector = "video.html5-main-video",
    -- Minimal scoped CSS applied ONLY while Lens is active (removed instantly on Ctrl+Alt+R)
    cef_css = [[
      html, body { overflow: hidden !important; background: #000 !important; }
      ytd-app > *:not(#content), #masthead-container, #secondary, #below,
      .ytp-chrome-top, .ytp-chrome-bottom, .ytp-gradient-top, .ytp-gradient-bottom,
      .ytp-ce-element, .ytp-pause-overlay { display: none !important; }
      #movie_player, .html5-video-container, video.html5-main-video {
        position: fixed !important; inset: 0 !important;
        width: 100vw !important; height: 100vh !important; object-fit: contain !important;
      }
    ]],
    -- Only hard-fallback to raw CEF if the <video> surface itself cannot mount
    fallback_on_missing_video = true,
  },

  -- 2. Reactive SPA navigation & player event subscriptions
  observe = {
    spa_events = { "yt-navigate-finish", "yt-page-data-updated" },
    media_events = { "timeupdate", "play", "pause", "ratechange", "volumechange", "loadedmetadata" },
    dom_debounce_ms = 180,
  },

  -- 3. Extract structured state from the live CEF document (graceful per-slot degradation)
  extract = function(page, cfg)
    local vid    = video_id_from(page.url)
    local player = page.json("window.ytInitialPlayerResponse") or {}
    local data   = page.json("window.ytInitialData") or {}
    local vd     = player.videoDetails or {}
    local media  = page.video.state() -- { time, duration, paused, rate, volume, muted, height, captions_on }

    -- Chapters: prefer YouTube structured markers, fall back to description timestamps
    local chapters = page.extract_chapters_yt(data)
    if #chapters == 0 then
      chapters = parse_desc_chapters(vd.shortDescription)
    end

    -- Signed-in ARIA state (stable across YouTube CSS renames)
    local like_btn = page.aria.first({ role = "button", name_prefix = "like this video" })
    local sub_btn  = page.aria.first({ role = "button", name_matches = "^(Subscribe|Subscribed|Unsubscribe)" })

    -- Privacy-preserving SponsorBlock (4-char SHA-256 video ID prefix; cached per video)
    local segments = (#cfg.sponsorblock > 0 and vid)
      and sb.fetch(vid, cfg.sponsorblock)
      or  {}

    return {
      video_id    = vid,
      title       = vd.title or page.text("h1.ytd-watch-metadata") or page.title,
      channel     = vd.author or page.text("#channel-name a"),
      published   = page.text("#info-strings yt-formatted-string"),
      views       = vd.viewCount,
      description = vd.shortDescription or "",
      media       = media,
      chapters    = chapters,
      segments    = segments,
      actions     = {
        liked       = like_btn and like_btn.pressed or false,
        like_label  = like_btn and like_btn.label or "Like",
        subscribed  = sub_btn and (sub_btn.name:find("^Subscribed") ~= nil) or false,
        sub_label   = sub_btn and sub_btn.name or "Subscribe",
      },
      -- Lazy loaders: only queried when the user opens Transcript or expands Comments
      transcript = lens.lazy(function()
        return page.fetch_caption_track(player, { prefer_lang = { "en", "auto" } })
      end),
      comments = (cfg.comments ~= "hidden") and lens.lazy(function()
        return page.query_all("ytd-comment-thread-renderer", { limit = 40 }, function(el)
          return {
            author = el:text("#author-text"),
            age    = el:text(".published-time-text"),
            likes  = el:text("#vote-count-middle"),
            body   = el:text("#content-text"),
          }
        end)
      end) or nil,
    }
  end,

  -- 4. Native GPUI controls -> real signed-in DOM mutations inside CEF
  actions = {
    play_pause  = function(page) page.video.toggle_play() end,
    seek        = function(page, sec) page.video.seek(sec) end,
    seek_rel    = function(page, delta) page.video.seek_relative(delta) end,
    set_rate    = function(page, rate) page.video.set_rate(rate) end,
    set_volume  = function(page, v) page.video.set_volume(v) end,
    toggle_mute = function(page) page.video.toggle_mute() end,
    toggle_cc   = function(page) page.click_aria({ role = "button", name_contains = "Subtitles/closed captions" }) end,
    toggle_like = function(page) page.click_aria({ role = "button", name_prefix = "like this video" }) end,
    toggle_sub  = function(page) page.click_aria({ role = "button", name_matches = "^(Subscribe|Subscribed)" }) end,
    save_list   = function(page) page.click_aria({ role = "button", name_contains = "Save to playlist" }) end,
    post_comment = function(page, text)
      page.click_aria({ role = "textbox", name_contains = "Add a comment" })
      page.fill_aria({ role = "textbox", name_contains = "Add a comment" }, text)
      page.click_aria({ role = "button", name = "Comment" })
    end,
  },

  -- 5. Auto-skip SponsorBlock segments with 1-key Undo toast (Backspace)
  on_timeupdate = function(page, state, sec)
    for _, seg in ipairs(state.segments) do
      if seg.auto_skip and sec >= seg.start_sec and sec < seg.end_sec - 0.5 then
        page.video.seek(seg.end_sec)
        lens.toast("Skipped " .. seg.category, { undo_seek = seg.start_sec })
        break
      end
    end
  end,

  -- 6. Right Panel About tab + Copy/Reading List/Agent Markdown export
  about_sections = function(state)
    return {
      { kind = "chapters",   title = "Chapters",   items = state.chapters },
      { kind = "transcript", title = "Transcript", lazy  = state.transcript, searchable = true },
    }
  end,

  to_markdown = function(state)
    local lines = {
      "# " .. state.title,
      "",
      string.format("- **Channel:** %s", state.channel or "Unknown"),
      string.format("- **URL:** https://www.youtube.com/watch?v=%s", state.video_id or ""),
      "",
    }
    if #state.chapters > 0 then
      lines[#lines + 1] = "## Chapters"
      for _, c in ipairs(state.chapters) do
        lines[#lines + 1] = string.format("- `%s` %s", lens.fmt_time(c.start_sec), c.title)
      end
      lines[#lines + 1] = ""
    end
    local tr = state.transcript and state.transcript:resolve() or {}
    if #tr > 0 then
      lines[#lines + 1] = "## Transcript"
      for _, row in ipairs(tr) do
        lines[#lines + 1] = string.format("- `[%s]` %s", lens.fmt_time(row.start_sec), row.text)
      end
    end
    return table.concat(lines, "\n")
  end,

  -- 7. Omarchy / Vim keyboard ergonomics inside VideoLens
  keys = {
    ["Space"]       = "lens.play_pause",
    ["k"]           = "lens.play_pause",
    ["j"]           = { "lens.seek_rel", -10 },
    ["l"]           = { "lens.seek_rel",  10 },
    ["["]           = { "lens.step_rate", -0.25 },
    ["]"]           = { "lens.step_rate",  0.25 },
    ["c"]           = "lens.toggle_cc",
    ["m"]           = "lens.toggle_mute",
    ["p"]           = "window.pip_toggle",
    ["f"]           = "window.fullscreen_toggle",
    ["/"]           = "panel.search_transcript",
    ["Ctrl+Alt+R"]  = "lens.toggle", -- instant zero-reload flip back to raw YouTube
  },
})
```

---

## 5. CLI, Lua configuration & phasing

```sh
omasium lens toggle --tab t12                 # flip Lens <-> raw CEF (zero reload)
omasium lens status --tab t12 --json
omasium lens list --json                      # installed templates + site adapters
omasium lens update                           # fetch community Lua adapter pack
```

```lua
-- ~/.config/omasium/config.lua
return {
  lenses = {
    auto_enable = { "youtube.com", "news.ycombinator.com" },
    dir = "~/.config/omasium/lenses",
    overrides = {
      youtube = { comments = "collapsed", default_rate = 1.25 },
    },
  },
}
```

### Delivery phasing
- **1.0 release:** Ship `ArticleLens` ([reader.md](reader.md)) + full `omasium-shield` YouTube ad blocking & opt-in SponsorBlock ([shield.md](shield.md#25-youtube-ad-blocking--opt-in-sponsorblock)).
- **Post-1.0 / v1.1 flagship track:** Ship the **Omasium Lenses** Lua runtime + `VideoLens` (YouTube first) and `ThreadLens` (HN / Reddit), reusing Phase 2 zero-copy CEF surfaces, Phase 4 Lua hosting, and Phase 8 `omasium-extract`.
