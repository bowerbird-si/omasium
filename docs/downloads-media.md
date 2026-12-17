# Omasium Downloads, Media Controls & Native GPUI Picture-in-Picture

17 December 2026 · [Product plan](plan.md) · [Implementation plan](implementation.md) · [Decisions](decisions.md) · [Right panel](right-panel.md) · [Windows & splits](windows.md) · [Memory architecture](memory.md) · [Lenses](lenses.md) · [CLI](cli.md) · [Lua configuration](configuration.md) · [Open design backlog](open-questions.md)

**Goal.** Give Omasium frictionless, developer-first file downloads (transient progress pill, native Wayland drag-out, 1-click path copy), calm per-tab & MPRIS media controls, and borderless floating **Picture-in-Picture (`app_id = omasium-pip`)** built natively in GPUI for Hyprland/Omarchy — without adding permanent toolbar icons to the 30 px top bar or surprising users with unwanted Auto-PiP popups.

---

## 1. Downloads: zero permanent top-bar clutter + developer drag-out

Driven natively in Rust through CEF's `CefDownloadHandler` (`OnBeforeDownload` / `OnDownloadUpdated`), keeping the [30 px top chrome bar](right-panel.md#1-spatial-permanence-unified-30-px-top-chrome-bar) clean whenever nothing is downloading:

```text
Idle (0 permanent downloads chrome):
┌─────────────────────────────────────────────────────────────────────────┐
│ ◧  shell ▾    🔒 github.com/omarchy/shell/pull/482        ⌕         ◨• │
└─────────────────────────────────────────────────────────────────────────┘

Active / just finished download (transient pill disappears after 15 s):
┌─────────────────────────────────────────────────────────────────────────┐
│ ◧  shell ▾    🔒 github.com/omarchy/shell/pull/482  ⌕  [↓ trace.json] ◨•│
└─────────────────────────────────────────────────────────────────────────┘
```

### 1.1 Transient Download Pill & Wayland drag-out
- **Appears only when needed:** Slides in quietly left of `◨•` with a thin radial progress ring and compact filename while a transfer is active. After completion, it lingers briefly (`downloads.pill_linger_secs = 15`, or clears immediately once dragged, clicked, or dismissed) so the top bar returns cleanly to zero clutter.
- **Native Wayland drag-out (`wl_data_source` + `text/uri-list`):** Leverages GPUI's native Linux Wayland outbound drag support so you can grab the finished pill (or any row in `Archive → Downloads`) and drop the file straight into **T3 Code, Ghostty, Slack, Discord, file managers, or web upload boxes**.
- **1-click developer actions (pill popover & `Archive → Downloads`):**
  - **Copy path** (copies absolute path straight to clipboard for terminal/editor paste)
  - **Open** / **Reveal in files**
  - **Send path to Agent** (drops the downloaded file path straight into the Right Panel's `Agent` tab when active)
  - **Pause / Resume / Cancel** (mid-transfer cancellation deletes partial `.crdownload` staging files cleanly)
  - **Delete file** (removes from disk and history cleanly)

### 1.2 Unified Archive (`Ctrl+J`) & safety invariants
- **Unified Archive scope:** Extends unified Archive (`Ctrl+H`) cleanly to **`Visited` · `Reading list` · `Saved` · `Notes` · `Downloads`** ([right-panel.md](right-panel.md#4-unified-archive-ctrlh-alongside-the-right-panel)), with **`Ctrl+J`** opening Archive directly on `Downloads`.
- **Private window downloads:** Save the file to disk as requested, but **never** persist the record to SQLite `Archive → Downloads` once the Private window closes (and never write `user.xdg.origin.url` xattrs).
- **External agent downloads:** Strictly gated by the `Files and capture` grant ([cli.md](cli.md#coverage-by-release)) and restricted to explicit approved destination directories — never silently overwriting user files in `~/Downloads`.
- **Executable hygiene:** Never auto-executes downloaded binaries, shell scripts, or `.desktop` files; optionally writes standard Linux `user.xdg.origin.url` extended attributes (`downloads.write_origin_xattr = true`) for provenance.

---

## 2. Media controls & native Omarchy MPRIS

### 2.1 Quiet per-tab mute & folded-rail Media Popover
- **Left rail per-tab mute:** Any tab actively playing audio displays a crisp speaker glyph (`🔊` / muted `🔇`). **Clicking the glyph toggles mute directly** via `CefBrowserHost::SetAudioMuted`, and **`Alt+Shift+M`** toggles mute on the focused tab (avoiding collisions with `Ctrl+M` in Archive/web terminals and `Ctrl+Alt+M` inside Reader Mode).
- **Transient top-bar Audio Pill (only while audible):** Appears quietly left of `◨•` *only* while at least one tab is producing audio (keeping sound controllable even when the left rail is folded). Clicking it opens a compact GPUI **Media Popover** (Escape-stack slot #3) listing every active media tab with:
  - **Play / Pause**
  - **Mute / Unmute**
  - **Jump to tab** (even across windows/workspaces)
  - **Pop out PiP**
- **RAM engine protection ([memory.md](memory.md#2-tiered-tab-lifecycle-state-machine)):** Audible tabs, active PiP tabs, and active WebRTC/Meet tabs automatically hold a `T0`/`T1` protection lock so background throttling or hibernation never cuts off music, podcasts, video, or meetings.

### 2.2 Native Linux MPRIS (`org.mpris.MediaPlayer2.omasium`)
- Published directly on the session D-Bus from Rust (`zbus`) — native Arch/Omarchy packaging avoids Snap/Flatpak D-Bus sandboxing failures.
- Integrates out of the box with Omarchy's hardware media keys (`XF86AudioPlay`, `XF86AudioPause`, `XF86AudioNext`, `XF86AudioPrev`, and `Shift+XF86AudioPlay` source switching in `/usr/share/omarchy/default/hypr/bindings/media.lua`), lock screen, and shell media widgets.
- **No zombie MPRIS state:** Releases active playback status immediately when the last media tab closes or stops.
- **Private-tab metadata privacy (`media.mpris_private = "hide"` by default):** Never leaks Private-window video titles, URLs, or thumbnails over D-Bus or onto the lock screen (`"hide"` suppresses MPRIS for Private tabs; `"generic"` exposes playback transport controls only with title `"Private playback"` and zero artwork).

---

## 3. Native GPUI Picture-in-Picture (`app_id = omasium-pip`) & calm Auto-PiP

### 3.1 Why GPUI owns PiP (CEF Alloy OSR reality)
Chromium's C++ Views PiP overlay (`VideoOverlayWindowViews`) does not integrate cleanly into Alloy OSR, and `documentPictureInPicture` (`CEF #3448`, `#3685`) requires explicit host handling. Omasium renders all Picture-in-Picture natively in GPUI under a single dedicated Wayland class (**`app_id = omasium-pip`**, title `"Picture-in-Picture — <title>"`):

1. **Standard `<video>` PiP (YouTube, Twitch, Vimeo, HTML5):** Mounts the tab's zero-copy DMA-BUF `<video>` surface (sharing the same zero-copy media viewport architecture as [lenses.md](lenses.md#1-core-architecture-live-cef-underneath-native-gpui-on-top)) inside a borderless Omarchy-themed GPUI frame with hover-only **Play/Pause · Mute · compact scrub bar · Back to tab** controls.
2. **Document PiP (`CEF_WOD_NEW_PICTURE_IN_PICTURE`, e.g. Google Meet controls):** Intercepts `CefLifeSpanHandler::OnBeforePopup` with `CEF_WOD_NEW_PICTURE_IN_PICTURE` and hosts that secondary OSR `CefBrowser` directly inside the same `omasium-pip` GPUI window — zero Chrome Views dependency and zero duplicate Chromium processes.

### 3.2 Native Omarchy Hyprland `+pip` fit
By setting `app_id = omasium-pip` and window title `"Picture-in-Picture — <title>"`, Omasium integrates directly with Omarchy's built-in Hyprland PiP rules (`/usr/share/omarchy/default/hypr/apps/pip.lua`):
- `float = true`
- **`pin = true`** (sticks smoothly across all Hyprland workspaces while you switch between browser, T3 Code, and terminal)
- `size = { 600, 338 }` (16:9 default, `keep_aspect_ratio = true`)
- `border_size = 0` & `hyprbars:no_bar = true`, anchored cleanly to the configured screen corner.

### 3.3 Manual-first (`Ctrl+Alt+P`) & anti-spam Auto-PiP
- **Manual toggle (`Ctrl+Alt+P` or Media Popover):** Always pops the focused video tab into `omasium-pip` on demand.
- **Calm default (`pip.auto = "off"`):** Never surprises you with unsolicited floating windows when glancing away from a tab. Users who want automatic PiP on tab switch can opt into:
  - **`"meetings"`** — triggers only for active WebRTC video calls (Google Meet, Zoom, Slack/Discord Huddles).
  - **`"media"`** — triggers for meetings plus eligible playing HTML5 videos (YouTube, Twitch, Vimeo).
- **Strict anti-spam eligibility gate (when `pip.auto = "media"`):**
  - Video **must be unmuted and audible within the last 2 seconds** (never fires on muted autoplay news/social clips).
  - Single active video track **≥ 320×180 px** and **≥ 15 s duration** (never fires on GIFs, ad loops, or hover previews).
- **Clean return semantics:**
  - Returning to the source tab automatically docks the `<video>` back into the page with zero reload and closes `omasium-pip`.
  - Closing `omasium-pip` pauses regular media playback, while **keeping active WebRTC/Meet calls alive** with audio intact so closing the floating call tile never hangs up a meeting.

---

## 4. Shortcuts, CLI & Lua configuration

| Shortcut | Action ID | Effect |
| --- | --- | --- |
| `Ctrl+J` | `archive.downloads` | Open unified Archive directly at **`Downloads`**. |
| `Alt+Shift+M` | `tab.mute` | Mute / unmute the focused tab (`CefBrowserHost::SetAudioMuted`). |
| `Ctrl+Alt+P` | `tab.pip` | Toggle native GPUI Picture-in-Picture (`omasium-pip`) for the focused tab. |

```sh
# Downloads (owner-authorized; external agents gated by Files & Capture grant)
omasium downloads list --json
omasium downloads copy-path --latest
omasium downloads cancel <id>
omasium downloads open <id>

# Media & Picture-in-Picture
omasium media list --json
omasium media mute --tab t12
omasium media play-pause --tab t12
omasium pip toggle --tab t12
omasium pip close
```

```lua
-- ~/.config/omasium/config.lua
return {
  downloads = {
    dir = "~/Downloads",
    ask_where = false,
    pill_linger_secs = 15,        -- transient top-bar pill; 0 = hide immediately after done
    write_origin_xattr = true,    -- user.xdg.origin.url (always disabled in Private windows)
  },
  media = {
    mpris = true,                 -- org.mpris.MediaPlayer2.omasium (Omarchy XF86Audio keys)
    mpris_private = "hide",       -- "hide" | "generic" (never leak Private titles/artwork)
    autoplay = "block_audible",   -- "allow" | "block_audible" | "block_all"
  },
  pip = {
    auto = "off",                 -- "off" (default) | "meetings" | "media"
    size = { 600, 338 },          -- 16:9 matching Omarchy pip.lua
    corner = "top_right",         -- "top_right" | "bottom_right" | "top_left" | "bottom_left"
    pin_across_workspaces = true, -- Hyprland pin = true
  },
}
```

---

## 5. Verification & phased rollout

| Phase | Deliverable & verification gate |
| --- | --- |
| **Phase 5 · Browsing alpha** | Ship `CefDownloadHandler` pipeline, transient top-bar Download Pill (`pill_linger_secs = 15`), `Archive → Downloads` (`Ctrl+J`), Copy path / Pause / Resume / Cancel / Delete, Private-window history exclusion, per-tab rail mute (`Alt+Shift+M`), and folded-rail transient Audio Pill + Media Popover. Verify mid-transfer cancellation removes partial files and Private downloads leave zero SQLite rows. |
| **Phase 6 · Omarchy desktop** | Ship GPUI Wayland outbound drag-out (`wl_data_source` `text/uri-list` into T3 Code / Ghostty / Slack), native `org.mpris.MediaPlayer2.omasium` (`zbus`, zero zombie state, `mpris_private = "hide"`), and native GPUI floating **Picture-in-Picture (`app_id = omasium-pip`)** supporting both zero-copy `<video>` surfaces and `CEF_WOD_NEW_PICTURE_IN_PICTURE` (`documentPictureInPicture`), Hyprland `pin = true` + `keep_aspect_ratio`, manual `Ctrl+Alt+P`, and opt-in Auto-PiP (`"off"` default / `"meetings"` / `"media"` with 2 s audible + size/duration anti-spam gate). |
