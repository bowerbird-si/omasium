# The shell on Rune

Since December 2026 Omasium's window and controls are drawn by [Rune](https://github.com/anomalyco/rune) (`anomalyco/rune`) instead
of GPUI. This page says how that works, what changed for users, what is worked around, and what was measured before the switch.

## How it works

- The views in `crates/omasium/src` are still written against GPUI's interface. `crates/rune-gpui` provides that interface: stand-ins
  for `gpui`, `gpui-base`, `gpui_platform`, `gpui_renderer_wgpu` and `gpui-macros`, about 9,000 lines that offer the part of GPUI the
  shell uses and draw it with Rune. GPUI itself is no longer a dependency, and neither are Omasium's patches to it.
- Rune has no releases yet, so `crates/rune-gpui/gpui/Cargo.toml` pins a commit of its `dev` branch: `080b6271e3f0d3e15b2d7c0a718265217a6a8084`.
- Pages go from Chromium to Rune's `NativeSurface` as DMA-BUFs in one to four planes, with no copy. Without a usable GPU they go as pixels.
- Rune keeps every Wayland seat apart by itself, so extra seats, such as those of automation plugins, don't take over the mouse.
- `omasium --check-surface` reports the GPU found. It no longer draws a test pattern, since Rune has no renderer without a window. Open
  `omasium://surface-test` to see one.

## Its own look

![The shell with its right panel open, and with two pages side by side](images/rune-shell.png)

The shell is one quiet surface with the pages on it as rounded cards. That is a layer over the views: every element passes through
`crates/omasium/src/look.rs` before Rune draws it, and that file restyles it, mostly by what it is (its colours, shape and role) and
by name only where needed.

- **Fewer lines:** the boxes around bars, panels and rows are gone, and so are the accent bars. Edges that remain are faint.
- **Selection:** the highlight behind the chosen tab, menu row, search result, settings page or segment glides to the next one.
- **Switches:** settings that said "On" or "Off" in a box are switches with a knob that slides.
- **Pages:** settings, archive, overview, reader and start page sit in the same card as a web page. In fullscreen the frame goes away.
- **Movement:** the rail and right panel slide, menus and dialogs open with a small spring, small buttons give when pressed, and long
  lists fade at their ends.
- **Compact:** the top bar is 32 px, against 30 in GPUI, and tab rows keep their height. The page has 6 px around it. In a narrow window the
  address field makes way for the buttons beside it. At 350 px wide it still clips the reload button.

It follows the Omarchy theme, light ones included. It costs no measurable speed: with and without the last round of polish, scrolling
on the GPU takes 8.2 ms per frame (p50), and the shell uses 7 to 9 % of a core.

## Compared with the GPUI shell

| | On Rune |
| --- | --- |
| Tabs, rail, folders, workspaces, pins, split view, peek, floating video, private windows, web apps | Same |
| Search panel, find, archive, overview, tab switcher, settings, shortcut guide, right panel, DevTools | Same |
| Page input: typing, IME text, clipboard, selects, context menus, drag, wheel, pinch, finger scroll with glide | Same |
| Resting fingers stops a glide | Same, through a workaround (draft 1) |
| Window classes for Hyprland rules (`omasium-pip` and so on) | Same, through a workaround (draft 3) |
| Frame rate follows the display, also when it changes | Same, through a hidden call (draft 8) |
| Command line, MCP, approvals, passkeys, session recovery | Same |
| Screen readers | Same checks pass; Rune can't offer "scroll into view", or "set value" outside text fields |
| Software mode without a GPU | Works, with about the same CPU use |
| Power-saver mode | GPUI drops to 30 fps, Rune doesn't |
| Text weight | Rune draws the medium and semibold the source asks for; GPUI often shows regular |

Known differences:

- The page is 12 px narrower and 8 px shorter, because of the frame around it.
- Alt and Super don't arrive from virtual keyboards whose keymap names them without mapping them, as `wtype`'s does (draft 11). Real
  keyboards are fine. The smoke tests use `scripts/test-path/wtype`, which sends a whole keymap.

## Results

Measured on 2026-12-23, before the switch, on Asahi Linux (ARM64, 16 KiB pages, 16 GiB RAM, 10 cores): release builds of the same Omasium
source, run in turns in a private 120 Hz Sway.

**The laptop was on battery in power-saver mode**, with other apps in use (load 5 of 10 cores), so compare the columns and not
with older numbers. GPUI caps itself at 30 fps in that mode. The scroll
rows had that cap off (`--no-power-saver`) except where noted. Half of the start-up runs and the memory rows are from one commit before
the scroll fix.

| | Rune | GPUI | |
| --- | --- | --- | --- |
| Window on screen, warm | **90 ms** | 150 ms | median of 19 starts |
| Page on screen, warm | **307 ms** | 337 ms | median of 19 |
| Window on screen, first start with empty caches | 351 ms | **187 ms** | median of 9; GPUI went second in 7 of them, which may help it a little |
| Page on screen, first start with empty caches | 616 ms | **391 ms** | median of 9 |
| Shell memory (RSS), idle, first start | 104 MiB | 111 MiB | median of 4 |
| Shell's own memory (private dirty), same runs | 29 MiB | 33 MiB | |
| Shell and engine together, private memory | 256 MiB | 243 MiB | |
| Scroll: time between window frames, p50 / p95 | 8.8 / 18.4 ms | 8.6 / 17.8 ms | median of 6 |
| Scroll: shell CPU | 15 % of a core | 14 % of a core | median of 6 |
| Scroll with GPUI's power-saver cap on | 9 ms, 14 % CPU | 42 ms, 7.5 % CPU | median of 4 |
| Software mode: shell CPU while scrolling | 73 % of a core | 74 % of a core | median of 3; one GPUI run without frames left out |
| Software mode: shell memory (RSS) | 137–187 MiB | 167 MiB | 2 samples each |
| Release binary, stripped | 73 MB | **55 MB** | |
| Crates in the shell's dependency tree | **382** | 670 | |
| Cold release build, `-j 2` | 717 s, 3.1 GiB peak | 580 s, 1.8 GiB peak | not a fair pair: the charger came off 4 minutes into Rune's |

The power-saver row matters on a laptop: in power-saver mode the GPUI shell scrolls at about 24 fps and uses half the CPU. Rune has no such
cap and keeps full speed.

### Finger scrolling needed help

Rune hands wheel events over with the frames: none for 30 ms, then two at once. Omasium measures a swipe's speed by when events come, so
equal swipes glided 750 to 4,900 px. `crates/rune-gpui/gpui/src/fingers.rs` now plays the movement back by the time it was made. Glides then
vary about as much as in GPUI (1,200 to 1,760 px in 19 of 20 swipes, one of 749), but the page follows the fingers one frame plus 4 ms later.

### What the picture looks like

- **Text:** equally sharp in both at 2× and 1.5×, for controls and page alike.
- **Theme:** a changed Omarchy theme shows up at once, dark to light included.

## What was checked

On 2026-12-26, with the merged source on ARM64 in private Sway sessions:

- 584 unit and integration tests, the ones that drive Chromium included.
- Every live suite CI runs, in software mode: pages, popups, passkeys, moves between windows, approvals, automation, inspection,
  recovery, start-up, presentation, reliability, keyboard, screen reader tree, media and desktop integration.
- On the GPU: pages, popups, moves between windows, recovery, start-up, presentation and keyboard. These suites compare what the compositor
  shows and fail when a page falls back to software.
- An update in place from the installed 0.4.3, with its tabs, bookmarks and a backup, and a restart.
- An audit of the whole change by a second reviewer. It found that windows closed by the compositor kept their page's GPU memory, that a
  window closed at once could stop the shell, and nine smaller things. All were fixed. Closing six windows with pages in them
  now leaves as many DMA-BUFs open as before.
- A second pass over those fixes. It found that retrying the GPU could reload pages in open windows, that closing a restored window
  before it was drawn stopped the session from being saved, and that a stalled Chromium process could hold up quitting. Those are fixed too.
- Typing right after Ctrl+T, Ctrl+L or Ctrl+K. Under load, 17 of 72 addresses lost their first letters, because the field wasn't on screen
  yet (draft 16). None did after the fix.
- Dragging a tab with a keyboard attached, as every real seat has. On compositors built on wlroots the drop did nothing (draft 17). The tests had
  missed it because their keyboards come and go. Now one stays attached.

The GPU suites ran before the second pass. During a later run of the unit tests this laptop's GPU driver hung, in the test that copies 1000 DMA-BUF
frames (`gpu_ownership`, which uses neither Rune nor the shell), and the desktop froze. Everything was repeated after the second pass, but with
the GPU hidden.

Not checked: a hand on a real touchpad (gestures were simulated), a real input method, moving a window between real displays, Orca, Intel, AMD
and NVIDIA GPUs, and a day of use. On x86_64 only CI has run it, without a GPU.

With less than about 1.5 GB of memory free on this laptop, the GPU can run out before the first window opens (draft 15).

## Comparing builds

```sh
scripts/shell-bench --shell old=PATH --shell new=PATH    # each needs omasium-cef beside it
```

`scripts/shell-bench` compares two builds of the shell. It attaches a virtual keyboard on purpose: GPUI draws unfocused windows at 30 fps, and without a keyboard nothing has
focus. An early run without one made GPUI look five times slower than it is.

## Found in Omasium along the way

Fixed with the switch:

- **Every exit left about 2 MB in `/tmp`.** The process ended before the thread that removes the engine's temporary folder.
- **Every normal exit was noted as a crash**, so the next start said it had restored an interrupted session.
- **The DevTools heading ran under its Close button** in a narrow panel.
- **Settings cut off "Done (Esc)"** in a narrow window.
- **Switches and check boxes didn't tell screen readers whether they are on.**

Still open:

1. **A resize during startup can be lost in software mode.** If the page area changes while Chromium is still creating
   the browser, the page can stay at the old size, or blank, until something else repaints it. Seen in 1 of 8 starts of the first prototype.
2. **A page that sets no background is black text on dark grey** in a dark theme. Chromium shows white there.
3. **Middle-clicking a link opens it in the same tab.** The helper's `on_open_urlfrom_tab` only looks at links to other apps.
4. **Browser shortcuts don't work while the Agent panel has the focus**, not even Ctrl+Q, and not even when there is no agent to type to.
5. **The shortcut guide is taller than a small window**, which cuts off its first and last rows.
6. **Finger scrolling may be slower than in Chromium.** GPUI multiplies touchpad movement by 3. Rune uses 12 and its
   source says Chromium does too; I did not check Chromium itself. The shell keeps GPUI's feel.

## Upstream issue drafts for `anomalyco/rune`

None of these have been filed. Line numbers are for `080b6271`. Search the issues again before filing; the last search was on
2026-12-23 and covered drafts 1 and 5 to 10.

Each draft says how it was checked: **traced** (seen in a run), **read** (from Rune's source only).

### 1. Linux/Wayland: no hold gesture, so an app can't stop its own fling when fingers rest

*Traced with a simulated gesture; not tried with a hand on the touchpad.*

- **What happens:** `rune-window` binds only the pinch object of `zwp_pointer_gestures_v1`
  (`unix/wayland/seat/mod.rs:250`). `get_hold_gesture` is generated in `rune-wayland` and never called.
  Resting two fingers on a touchpad sends no `wl_pointer.axis`, so an `El::on_wheel` handler that runs its
  own momentum gets nothing to stop it with.
- **Why it matters:** Wayland sends no momentum (`WheelEvent::momentum` is macOS only), so a canvas or web
  view must coast by itself. People expect a touch to stop it.
- **Workaround:** `WindowHandle::with_raw_display_handle` gives the display, so an app can bind the gesture itself with its own event
  queue and drop it in `on_display_close`. It works (`crates/rune-gpui/gpui/src/hold.rs`), but every app would need these 220 lines.
- **Suggestion:** bind the hold gesture where the compositor has version 3, and deliver it as a `WheelEvent`
  with zero deltas and `phase: Began`, or as its own event. Rune's own scroll views could use it too.

### 2. A `NativeSurface` in a shared window never shows new frames unless something else redraws

*Traced: 1 distinct frame in 2 s of a 60 fps page, against 55 in GPUI. With the workaround, 146.*

- **What happens:** the waker given to `App::setup` wakes the app that made it. In a `.windowless()` app whose windows come from
  `open_shared_window`, that wake reaches no window, so frames pushed to a surface wait for the next input. `SharedWindowSpec` has no `setup` of
  its own, and `AppHandle::update_if` returning `false` doesn't redraw either. Nothing warns about it.
- **Workaround:** `surface.set_waker(Arc::new(move || window_handle.wake_app()))`. It works, but `WindowHandle::wake_app` is
  `#[doc(hidden)]` (`rune-host/src/window/handle.rs:475`).
- **Suggestion:** make `WindowHandle::wake` public and mention it in the docs of `NativeSurface::set_waker`. Better still, a mounted
  surface could wake the windows that show it, with no waker to set.

### 3. Linux: windows opened with `open_shared_window` can't have their own `app_id`

*Traced.*

- **What happens:** `App` and `WindowSpec` have `app_id`, `SharedWindowSpec` doesn't, and `rune::set_app_id` counts only the first time
  (`app_args.rs:111`). A picture-in-picture window therefore has the main window's class, and no Hyprland or Sway rule can float it.
  There is also no call to change the class of an open window.
- **Workaround:** send `xdg_toplevel.set_app_id` through `rune-window`'s `xdg_toplevel()` before the first frame (`crates/rune-gpui/gpui/src/class.rs`).
- **Suggestion:** `SharedWindowSpec::app_id`, and `WindowHandle::set_app_id`.

### 4. A `NativeSurface` draws nothing on the CPU painter, without a word

*Traced on a window that never gets a GPU.*

- **What happens:** the CPU painter knows it can't draw the frame (`NeedsGpu::NativeSurface`, `rune-cpu-boot/src/lib.rs:519`), and the window shows an
  empty hole. That holds for `push_bytes` frames too, which are ordinary pixels.
- **Effect:** video or an embedded view is missing on machines without a usable GPU, and the app can't tell.
- **Workaround:** use `Pixels` when there is no GPU, which needs draft 6 to know.
- **Suggestion:** draw byte frames like any image on the CPU painter. For DMA-BUF frames, log once and expose it.

### 5. `native_surface::linux::import_formats()` leaves out what a producer needs to pick a modifier

*Traced: the producer handshake needs these fields; the shell fills them with guesses.*

- **What happens:** it returns `(fourcc, modifier)` pairs. A producer allocating for Rune also needs the
  modifier's memory plane count and largest extent. Rune already has the plane count
  (`native_surface/linux/vulkan.rs:159`) and checks it at import.
- **Effect:** the app must guess (here: one plane, 16384 px). A wrong guess shows up only as a failed import
  after frames are flowing.
- **Suggestion:** return a struct with `fourcc`, `modifier`, `plane_count`, `max_extent`, and whether Rune
  samples it directly or copies.

### 6. No signal when a window's GPU becomes known, or never will

*Traced.*

- **What happens:** `device_uuid()`, `import_target()` and `import_formats()` are empty until a window's Vulkan
  device exists, and nothing says when that is, or that the window will stay on the CPU painter. An app that starts a producer process next to its
  window has to poll and then give up after a guess. This one polls every 4 ms and gives up after a fixed wait, which delays every start
  without a GPU.
- **Suggestion:** an `on_gpu_ready` hook that also reports "none", or a waker that `native_surface::linux` calls once.

### 7. `Dmabuf` can report a failed import or a dropped frame, but not both

*Read, then worked around.*

- **What happens:** `on_read` runs with `Err` when an import fails, but is dropped unrun if the frame is
  replaced before it is drawn. `GpuFrame::on_release` runs in both cases, without the error, and replaces
  `on_read`. A producer with a fixed pool needs both: every slot back, and errors to renegotiate on.
- **Workaround:** move a guard into the `on_read` closure whose `Drop` returns the slot. It works
  (every slot except the one on screen came back in each run) but nothing in the docs suggests it.
- **Suggestion:** let `on_release` add to `on_read`, or document the guard pattern next to `on_read`.

### 8. No public way to read the display's refresh rate

*Traced: with a fixed guess, pages ran at 60 fps on a 120 Hz display.*

- **What happens:** `display_hz` exists in `rune-host` (`window/host/draw.rs:745`) but is `#[doc(hidden)]`, and
  neither `Cx`, `Tx` nor `WindowHandle` has an equivalent. An app that drives an outside renderer (CEF's
  windowless frame rate, a video decoder, a game) must match it. 
- **Workaround:** `WindowHandle::native_window()`, which is hidden too, then `current_monitor()` and `refresh_rate_millihertz()` from `rune-window`.
- **Suggestion:** a rate on `Display`, or `Cx::refresh_hz()` with a rebuild when the window moves to another display.

### 9. `--window-script` can't replay `shortcut` steps that `--script` accepts

*Traced: `rune-script-error … a window does not replay Shortcut`.*

- **What happens:** the same script file works headless and stops a live window at the first `shortcut` step
  (`rune-devtools/src/tooling/events.rs:134`). `{"type":"key","name":"l","ctrl":true}` works in both.
- **Suggestion:** replay it as the matching key press, or say in the error to use `key` with modifiers.

### 10. Linux/Wayland: the first frame is always drawn at scale 1

*Traced on Sway and Hyprland. GPUI does the same, so this is an optimisation, not a regression.*

- **What happens:** a compositor sends `preferred_scale` only after the surface has a buffer. On a 2× display
  Rune draws and commits a 1280×820 buffer, then gets scale 2 and the tiled size 4 ms later, and the right
  frame lands about 55 ms after the first (debug build). Apps also see a first `on_layout` with a size and scale that are both wrong.
- **Effect here:** the page was created at the provisional size and resized while Chromium was still starting,
  which in software mode sometimes lost the resize. The first prototype had to wait for the first presented frame.
- **Suggestion:** when every `wl_output` reports the same scale, start with it. Failing that, let an app ask
  whether the scale is confirmed yet.

### 11. Linux/Wayland: Alt and Super are lost with keymaps that name them but don't map them

*Traced with `wtype`, whose generated keymap does this.*

- **What happens:** `rune-window` finds Alt and Super by probing the virtual modifiers (`unix/xkb/state.rs:52`). If a keymap declares `Alt` without mapping
  it to a real modifier, the mask is empty and Alt shortcuts don't fire, although the compositor sends `Mod1`.
- **Effect:** automated tests and on-screen keyboards that make small keymaps can't press Alt shortcuts. `scripts/test-path/wtype` works
  around it here with a full keymap.
- **Suggestion:** use `Mod1` and `Mod4` when the probe finds no bits, not only when the modifier isn't declared.

### 12. Accessibility: an element can't handle its own actions

*Traced over AT-SPI.*

- **What happens:** `on_a11y_action` hears only about descendants. On the same element as `a11y_actions` it is never called.
  The docs say "enclosing", but nothing reports the mistake.
- **Also:** "scroll into view" can't be offered at all, and "set value" only on text inputs, so a custom slider or a web page's fields can't take them.
- **Suggestion:** let the element's own handler run first, and accept both actions in `a11y_actions`.

### 13. `on_drag` is dropped without notice on an element that has a drag payload

*Traced.*

- **What happens:** an element with `on_drag_payload` and `on_drag` only gets the payload. An ancestor whose `on_drag` lists more
  `pointer_buttons` also takes the secondary and middle presses meant for a draggable child, so a context menu or middle-click on a tab stops working.
- **Suggestion:** a debug warning for the first, and for the second let the innermost element that handles a button have it.

### 14. Finger scroll events reach `on_wheel` in step with frames, not as they arrive

*Traced: gaps of 16 to 32 ms, then two events within 0.1 ms, for a finger that moved every 16 ms.*

- **What happens:** while a window draws, its thread waits for the display, and wheel events queue up until the next frame. `WheelEvent::time` has the
  true time, but a handler that measures speed by its own clock, as code from other toolkits does, gets it wrong by a factor of up to three.
- **Workaround:** use `WheelEvent::time`, or play the movement back evenly.
- **Suggestion:** say so in the docs of `on_wheel`, next to `time`. A velocity on the `Ended` event would spare every app the estimate.

### 15. Linux: after three GPU losses a window stays dead, though the CPU painter could draw it

*Traced once: five browsers at a time with 1.5 GB of memory free. The desktop ran short of GPU memory.*

- **What happens:** the surface fails with "Vulkan out of memory". After three losses in 5 minutes Rune looks for a software GPU adapter, finds none ("fallback
  request returned IntegratedGpu"), and stops drawing. The app runs on behind a window that no longer changes, also once memory is free again.
- **Suggestion:** go back to the CPU painter that draws the first frames, and try the GPU again now and then.

### 16. Keys pressed between asking for a text field's focus and its first frame are lost

*Traced.*

- **What happens:** a shortcut opens a panel with a text field and calls `focus_when_shown`. Until the field is drawn, what the user types goes
  nowhere, and the first key press also drops the request (`el/tx/focus.rs:87`). A fast typist loses a letter or two, more when frames are slow.
- **Workaround:** the app holds the keys back, asks again before each frame, and types them once the field reports the focus.
- **Suggestion:** keep key presses that insert text while such a request waits, and give them to the field.

### 17. Linux/Wayland: a drop within the app is cancelled when the focus blinks as the button is let go

*Traced on Sway 1.12.*

- **What happens:** for `on_drag_payload` Rune starts a Wayland drag. When it ends, wlroots sends `wl_keyboard.leave` and `enter` for the same surface, and
  then `wl_data_device.drop`. Rune cancels the drag on the first, so `on_payload_drop` never runs. Without a keyboard on the seat it works.
- **Workaround:** the app treats a cancelled drag as dropped when its window lost the focus and has it back already.
- **Suggestion:** while a Wayland drag is on, leave its end to the data device.

### Notes too small for an issue

- With the default motion, large content such as a page is seen twice while it fades to another. `instant_changes()` stops that for children, but the
  element's own entrance needs `Transition::none()` as well. The docs of one could name the other.
- `clip_rounded` also cuts the element's own shadow. Its docs could say so.
- An icon with a fixed paint ignores `.color()`.
- A new `on_layout` handler on an unkeyed element isn't called while the rectangle stays the same.
- There is no synchronous clipboard read, no per-span font family except monospace, and no automatic margins.
- Focus asked for through an `AppHandle` update reaches only the primary window.
- A window that opens under a pointer at rest gets `on_wheel` but no `on_pointer_move`, and `WheelEvent` has no window coordinates, so the app can't tell where in the window it is.
- `poll` returning `true` while waiting for the GPU logs "returned true but nothing changed".
- An `axis_stop` without an `axis_source` before it is not delivered as `Ended`. Virtual pointers send it that way.
- A release build without `tooling` ignores `--snap`, `--tree` and `--script` and opens a window. An error would be
  kinder, above all in CI.
- `TextEdit` implements `Drop` (it wipes its text), so `TextEdit { .. , ..Default::default() }` fails with
  E0509. A line in its docs would save a compile cycle.
- `WheelEvent` doesn't say that finger scrolls arrive multiplied by 12
  (`FINGER_POINTS_PER_AXIS_UNIT`, `seat/axis.rs:76`), or that `x` and `y` are relative to the element that handles it. An app with its own physics
  needs both.
- Open issue [#11509](https://github.com/anomalyco/rune/issues/11509) asks for checks of IME in custom text
  inputs on Wayland. Replayed preedit and commit events reach a web page correctly here, including Japanese,
  with the caret box from `ime_cursor()`. A real input method was not tried.
