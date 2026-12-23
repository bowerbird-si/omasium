# Omasium on Rune: A/B notes

An experiment on branch `experiment/rune-shell-ab`, not for merging. It asks whether
[`anomalyco/rune`](https://github.com/anomalyco/rune) could replace GPUI for Omasium's window and controls.
Measured on 2026-12-23 on Asahi Linux (ARM64, 16 KiB pages, 16 GiB RAM, 10 cores).

- **Rune:** `dev` at `080b6271e3f0d3e15b2d7c0a718265217a6a8084`
- **GPUI:** Omasium's shell on GPUI 0.3.0; the installed 0.4.3 release for runtime numbers

## Verdict

Rune can carry a browser shell. Pages reach the screen without a CPU copy, and typing, scrolling, popups and tabs
work. It starts faster, uses less memory, and is much easier to test without a screen. Scrolling is a tie.

I would not move Omasium to it now. The prototype covers a small part of the real shell, Rune has no release to
pin beyond a `dev` commit, and touchpad flings can't yet be stopped by resting your fingers. It is worth
another look once draft 1 below is solved.

## Results

| | Rune prototype | GPUI Omasium | |
| --- | --- | --- | --- |
| First window on screen | **64 ms** | 153 ms | median of 8, release builds |
| Page visible | **295 ms** | 366 ms | median of 8, local page |
| Shell memory (RSS), idle | **74 MiB** | 106 MiB | median of 4; single samples ranged 66–80 and 85–106 |
| Shell's own memory (private dirty) | **18 MiB** | 32 MiB | median of 4 |
| Shell and engine together, private memory | 189 MiB | 181 MiB | median of 4; the engine dominates |
| Shell CPU, idle | 0 % | 0–0.3 % | over 3 s |
| Scroll: time between window frames, p50 / p95 | 8.3 / 9.1 ms | 8.3 / 9.3 ms | median of 6, 120 Hz |
| Scroll: frames later than 12.5 ms | 2–3 of ~315 | 0–2 of ~315 | range over 6 runs |
| Scroll: shell CPU | 8.8 % of a core | 11.3 % of a core | median of 6 |
| Page bytes copied by the CPU | 0 | 0 | |
| Release binary, stripped | 48.1 MB | 53.8 MB | |
| Crates in the shell's dependency tree | 266 | 670 | |

Read these with the feature gap in mind. The prototype is about 3,300 lines; the GPUI shell's crate is about 100,000,
with settings, vault, sync, reader, extensions and more. Its startup, memory, CPU and size include all of that. The numbers show
that Rune adds no cost here, not that a finished shell would keep the whole lead.

### Building (`-j 2`, `debug = 0`)

| | Rune | GPUI |
| --- | --- | --- |
| Framework only, cold dev build | 91 s, 2.7 GiB peak | 117 s, 1.8 GiB peak |
| Whole shell, cold dev build | 101 s, 2.8 GiB peak | 144 s, 2.2 GiB peak |
| Whole shell, rebuild after touching a file | 1.6 s, 1.5 GiB peak | 2.9 s, 2.0 GiB peak |
| Whole shell, cold release build | 527 s, 2.9 GiB peak | not measured |

Peaks are memory summed over all compiler processes. Rune's worst single process is `rustc` on `rune_runtime`: 1.9 GiB
in dev, 2.4 GiB in release. That fits this machine at `-j 2`, but it is the crate to watch. Light tests ran beside
some of the dev builds, so treat differences under 10 % as noise. The rebuild touches a file without changing it.

### Software mode (no DMA-BUF)

Rune kept 120 Hz pacing (p50 8.3 ms, p95 12–15 ms) at 80–90 % of a core. GPUI caps this mode at 60 fps on purpose
(`web.rs:1087`) and used 55 %. A finished Rune shell should keep that cap. In a debug build this path is slow enough
to delay input by a second or more.

### What the picture looks like

- **Text:** equally sharp in both at 2× and 1.5×, for controls and page alike.
- **Theme:** a changed Omarchy theme shows up in the Rune shell in about 50 ms, dark to light included.
- **Look:** a rounded page card on a quiet ground, and an address pill that grows into a search panel over a dimmed
  page. The selected-tab pill slides between tabs. Rune gives these as properties (`matched`, springs, blur).

### Testing without a screen

This is Rune's clearest advantage. `--scene browsing --snap out.png` gives a pixel-exact picture in about 0.7 s in a debug
build, and `--tree` gives the layout and roles as JSON. `--window-script` replays keys, wheel phases and input-method text into a
real window that needs no focus. Omasium's GPUI tests need a private Sway and `wtype` for the same.

Release builds need the `rune/tooling` feature for this. Without it, `--snap` is ignored and a normal window opens.

## Checked, and not checked

`scripts/live-test.py` drives a real window with a real helper through 18 checks: typing, Japanese preedit and commit,
click position, wheel notch, swipe and fling, a `<select>` popup, a `target=_blank` tab, address entry, Back, and a clean exit.

- **GPU path:** 18 of 18.
- **Software path:** 17 of 18 in two runs with the app code optimised. A different check missed its time window each
  time. It fails three checks in a plain debug build, for the slowness above. No scripted run in a full release build.
- **Unit tests:** 13 pass; clippy and rustfmt are clean.
- **Not tested:** a hand on a real touchpad, a real input method, moving between displays, and long sessions.
- **Not built:** the optional Reader comparison, and permission prompts (always denied).
- **One odd run:** in the first scroll pass, one GPUI run recorded no scrolling and one Rune run was choppy (36 late
  frames). Neither came back in the next 6 pairs, which are the ones in the table. The cause is unknown.

## Running it

```sh
cd crates/omasium-rune
cargo build -j 2
ln -sf /usr/lib/omasium/omasium-cef target/debug/omasium-cef   # the installed helper
target/debug/omasium-rune https://example.org

scripts/live-test.py                                            # end to end, about 20 s
scripts/ab-bench.py --shell rune=$PWD/target/release/omasium-rune --shell gpui=/usr/bin/omasium
scripts/measure-build.py LABEL -- cargo build -j 2              # wall time and peak memory
```

It keeps its own profile in `~/.local/share/omasium-rune`, away from Omasium's. The crate is its own workspace, so the main
`Cargo.lock` and build never see Rune. It reuses Omasium's transport, routing and scroll code by path.

`ab-bench.py` runs both shells in a private Sway. It attaches a virtual keyboard on purpose: GPUI draws
unfocused windows at 30 fps, and without a keyboard nothing has focus. An early run without one made GPUI look
five times slower than it is.

## Found in Omasium along the way

Nothing outside the new crate was changed for these.

1. **Every exit leaves about 2 MB in `/tmp`.** The installed 0.4.3 left its `/tmp/omasium-XXXXXX` folder behind in 4 of 4
   exits. The thread that removes it (`engine.rs:486`) is detached, and the process ends first. Waiting for it on quit fixes
   it; the Rune shell does and left 0 of 4.
2. **A resize during startup can be lost in software mode.** If the page area changes while Chromium is still creating
   the browser, the page can stay at the old size, or blank, until something else repaints it. It happened in 1 of 8 starts
   here. The prototype avoids it by creating the page once the window has its real size (36 of 36 starts).
   GPUI may not hit it in practice; not checked.
3. **Middle-clicking a link opens it in the same tab.** The helper has no `OnOpenURLFromTab` handler. Seen in the Rune
   shell with the installed helper; the GPUI shell uses the same helper but was not tried.
4. **Finger scrolling may be slower than in Chromium.** GPUI multiplies touchpad movement by 3. Rune uses 12 and its
   source says Chromium does too; I did not check Chromium itself. The prototype matches GPUI's feel.

## Upstream issue drafts for `anomalyco/rune`

None of these have been filed. Line numbers are for `080b6271`. On 2026-12-23 a title and text search of
Rune's issues found no match for any of them; search again before filing.

Each draft says how it was checked: **traced** (seen in a run), **read** (from Rune's source only).

### 1. Linux/Wayland: no hold gesture, so an app can't stop its own fling when fingers rest

*Read; not tried with a hand on the touchpad.*

- **What happens:** `rune-window` binds only the pinch object of `zwp_pointer_gestures_v1`
  (`unix/wayland/seat/mod.rs:250`). `get_hold_gesture` is generated in `rune-wayland` and never called.
  Resting two fingers on a touchpad sends no `wl_pointer.axis`, so an `El::on_wheel` handler that runs its
  own momentum gets nothing to stop it with.
- **Why it matters:** Wayland sends no momentum (`WheelEvent::momentum` is macOS only), so a canvas or web
  view must coast by itself. Every macOS user expects a touch to stop it.
- **Suggestion:** bind the hold gesture where the compositor has version 3, and deliver it as a `WheelEvent`
  with zero deltas and `phase: Began`, or as its own event. Rune's own scroll views could use it too.
- **Prior art:** Omasium carries a small patch to `gpui_platform_linux` that does this
  (`patches/gpui_platform_linux`).

### 2. `native_surface::linux::import_formats()` leaves out what a producer needs to pick a modifier

*Traced: the producer handshake needs these fields; the prototype fills them with guesses.*

- **What happens:** it returns `(fourcc, modifier)` pairs. A producer allocating for Rune also needs the
  modifier's memory plane count and largest extent. Rune already has the plane count
  (`native_surface/linux/vulkan.rs:159`) and checks it at import.
- **Effect:** the app must guess (here: one plane, 16384 px). A wrong guess shows up only as a failed import
  after frames are flowing.
- **Suggestion:** return a struct with `fourcc`, `modifier`, `plane_count`, `max_extent`, and whether Rune
  samples it directly or copies.

### 3. No signal when a window's GPU becomes known

*Traced.*

- **What happens:** `device_uuid()`, `import_target()` and `import_formats()` are empty until a window's Vulkan
  device exists, and nothing says when that is. An app that starts a producer process next to its window has to
  poll. This prototype calls `tx.wake_after(8 ms)` until they answer, 15–20 ms after the producer starts.
- **Suggestion:** an `App::on_gpu_ready` hook, or a waker that `native_surface::linux` calls once.

### 4. `Dmabuf` can report a failed import or a dropped frame, but not both

*Read, then worked around.*

- **What happens:** `on_read` runs with `Err` when an import fails, but is dropped unrun if the frame is
  replaced before it is drawn. `GpuFrame::on_release` runs in both cases, without the error, and replaces
  `on_read`. A producer with a fixed pool needs both: every slot back, and errors to renegotiate on.
- **Workaround:** move a guard into the `on_read` closure whose `Drop` returns the slot. It works
  (every slot except the one on screen came back in each run) but nothing in the docs suggests it.
- **Suggestion:** let `on_release` add to `on_read`, or document the guard pattern next to `on_read`.

### 5. No public way to read the display's refresh rate

*Read.*

- **What happens:** `display_hz` exists in `rune-host` (`window/host/draw.rs:745`) but is `#[doc(hidden)]`, and
  neither `Cx`, `Tx` nor `WindowHandle` has an equivalent. An app that drives an outside renderer (CEF's
  windowless frame rate, a video decoder, a game) must match it. The prototype asks `hyprctl`.
- **Suggestion:** `Cx::refresh_hz()` with a rebuild when the window moves to another display.

### 6. `--window-script` can't replay `shortcut` steps that `--script` accepts

*Traced: `rune-script-error … a window does not replay Shortcut`.*

- **What happens:** the same script file works headless and stops a live window at the first `shortcut` step
  (`rune-devtools/src/tooling/events.rs:134`). `{"type":"key","name":"l","ctrl":true}` works in both.
- **Suggestion:** replay it as the matching key press, or say in the error to use `key` with modifiers.

### 7. Linux/Wayland: the first frame is always drawn at scale 1

*Traced on Sway and Hyprland. GPUI does the same, so this is an optimisation, not a regression.*

- **What happens:** a compositor sends `preferred_scale` only after the surface has a buffer. On a 2× display
  Rune draws and commits a 1280×820 buffer, then gets scale 2 and the tiled size 4 ms later, and the right
  frame lands about 55 ms after the first (debug build). Apps also see a first `on_layout` with a size and scale that are both wrong.
- **Effect here:** the page was created at the provisional size and resized while Chromium was still starting,
  which in software mode sometimes lost the resize. The prototype now waits for the first presented frame.
- **Suggestion:** when every `wl_output` reports the same scale, start with it. Failing that, let an app ask
  whether the scale is confirmed yet.

### Notes too small for an issue

- A release build without `tooling` ignores `--snap`, `--tree` and `--script` and opens a window. An error would be
  kinder, above all in CI.
- `TextEdit` implements `Drop` (it wipes its text), so `TextEdit { .. , ..Default::default() }` fails with
  E0509. A line in its docs would save a compile cycle.
- `WheelEvent` doesn't say that finger scrolls arrive multiplied by 12
  (`FINGER_POINTS_PER_AXIS_UNIT`, `seat/axis.rs:76`). Its comment says the value is Chromium's. An app with its own physics
  needs to know it is there.
- Open issue [#11509](https://github.com/anomalyco/rune/issues/11509) asks for checks of IME in custom text
  inputs on Wayland. Replayed preedit and commit events reach a web page correctly here, including Japanese,
  with the caret box from `ime_cursor()`. A real input method was not tried.
