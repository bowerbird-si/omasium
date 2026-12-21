#![cfg(feature = "cef")]

use std::io::{BufReader, Read};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use omasium::{
    Control, Event, Input, PageBounds, PageLayout, Route, ScaleMode, Update, is_incomplete_bgra,
    pixel_bytes, receive, send, zoom_level_for_factor,
};

const HELPER: &str = env!("CARGO_BIN_EXE_omasium-cef");

struct LiveHarness {
    socket: UnixStream,
    reader: BufReader<UnixStream>,
    child: Child,
    _profile: tempfile::TempDir,
    document: u64,
    last_title: String,
}

#[derive(Debug)]
struct PaintFrame {
    document: u64,
    layout_revision: u64,
    scale_mode: ScaleMode,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl LiveHarness {
    fn spawn(
        route: Route,
        layout: PageLayout,
        wayland_dir: Option<(&Path, &str)>,
        extra_args: &[&str],
    ) -> Self {
        let profile = tempfile::Builder::new()
            .prefix("omasium-geom-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = profile.path();
        let (socket, peer) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let reader = BufReader::new(socket.try_clone().unwrap());
        send(&socket, &(route, layout)).unwrap();

        let mut cmd = Command::new(HELPER);
        cmd.env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("LANGUAGE", "en_US")
            .env_remove("DISPLAY")
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .args([
                "--live",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--no-first-run",
            ]);
        if let Some((runtime_dir, display)) = wayland_dir {
            omasium::apply_wayland_cef_gpu_env(&mut cmd);
            cmd.env("XDG_RUNTIME_DIR", runtime_dir)
                .env("WAYLAND_DISPLAY", display)
                .arg("--ozone-platform=wayland");
        } else {
            cmd.args(["--ozone-platform=headless", "--disable-gpu"]);
        }
        cmd.args(extra_args);
        let child = cmd
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        Self {
            socket,
            reader,
            child,
            _profile: profile,
            document: 0,
            last_title: String::new(),
        }
    }

    fn send(&self, control: Control) {
        send(&self.socket, &control).unwrap();
    }

    fn click(&self, layout: &PageLayout, window_x: f32, window_y: f32) {
        let (x, y) = layout
            .hit_test(window_x, window_y)
            .expect("click must fall inside page bounds");
        self.click_view(layout.revision, x, y);
    }

    fn click_view(&self, layout_revision: u64, x: i32, y: i32) {
        for down in [true, false] {
            self.send(Control::Input {
                document: self.document,
                layout_revision,
                input: Input::Pointer {
                    x: x as f32,
                    y: y as f32,
                    modifiers: if down { 1 << 4 } else { 0 },
                    action: omasium::pointer::PointerAction::Button {
                        button: omasium::pointer::PointerButton::Left,
                        down,
                        count: 1,
                    },
                },
            });
        }
    }

    fn next_message(&mut self, deadline: Instant) -> Option<(Event, Vec<u8>)> {
        while Instant::now() < deadline {
            match receive::<Event>(&mut self.reader) {
                Ok(event) => {
                    let mut pixels = vec![];
                    if let Update::Paint { width, height, .. } = event.kind {
                        pixels.resize(pixel_bytes(width, height).unwrap(), 0);
                        self.reader.read_exact(&mut pixels).unwrap();
                    }
                    return Some((event, pixels));
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(err) => panic!("helper stream error: {err}"),
            }
        }
        None
    }

    fn wait_committed(&mut self, route: Route, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while let Some((event, _)) = self.next_message(deadline) {
            match event.kind {
                Update::Committed(actual) if actual == route => {
                    self.document = event.document;
                    return;
                }
                Update::Title(title) => self.last_title = title,
                Update::Failed(reason) => panic!("load failed: {reason}"),
                Update::RendererExited(code) => panic!("renderer exited: {code}"),
                _ => {}
            }
        }
        panic!("timed out waiting for commit of {route:?}");
    }

    fn wait_paint_and_title(
        &mut self,
        expected_rev: u64,
        title_needles: &[&str],
        timeout: Duration,
    ) -> PaintFrame {
        let deadline = Instant::now() + timeout;
        let mut frame: Option<PaintFrame> = None;
        while Instant::now() < deadline {
            let title_ok = title_needles
                .iter()
                .all(|needle| self.last_title.contains(needle));
            // The compositor can resize the backing buffer before the page
            // has reflowed. Title and paint notifications arrive independently.
            // Wait for the fixture's center cross at the new size, then check
            // each independent corner marker, scale and dimensions below.
            if title_ok
                && frame.as_ref().is_some_and(|paint| {
                    !self.last_title.starts_with("geometry ") || center_lines_ready(paint)
                })
            {
                return frame.take().unwrap();
            }
            let Some((event, pixels)) = self.next_message(deadline) else {
                break;
            };
            match event.kind {
                Update::Title(title) if event.document == self.document => {
                    self.last_title = title;
                }
                Update::Paint {
                    layout_revision,
                    scale_mode,
                    width,
                    height,
                    ..
                } if event.document == self.document && layout_revision == expected_rev => {
                    assert!(
                        !is_incomplete_bgra(&pixels, width, height),
                        "received blank or partial BGRA frame"
                    );
                    frame = Some(PaintFrame {
                        document: event.document,
                        layout_revision,
                        scale_mode,
                        width,
                        height,
                        pixels,
                    });
                }
                Update::Failed(reason) => panic!("helper failed: {reason}"),
                Update::RendererExited(code) => panic!("renderer exited: {code}"),
                _ => {}
            }
        }
        panic!(
            "timed out waiting for rev {expected_rev} with title needles {title_needles:?}; last_title={:?}, got_frame={}",
            self.last_title,
            frame.is_some()
        );
    }

    fn wait_title(&mut self, needles: &[&str], timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if needles
                .iter()
                .all(|needle| self.last_title.contains(needle))
            {
                return self.last_title.clone();
            }
            let Some((event, _)) = self.next_message(deadline) else {
                panic!(
                    "timed out waiting for title {needles:?}; last_title={:?}",
                    self.last_title
                );
            };
            match event.kind {
                Update::Title(title) if event.document == self.document => {
                    self.last_title = title;
                }
                Update::Failed(reason) => panic!("helper failed: {reason}"),
                Update::RendererExited(code) => panic!("renderer exited: {code}"),
                _ => {}
            }
        }
    }

    fn shutdown(mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            match self.child.try_wait().unwrap() {
                Some(status) => {
                    assert!(status.success(), "helper exited with {status}");
                    return;
                }
                None if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                None => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!("helper did not exit cleanly after EOF");
                }
            }
        }
    }
}

impl Drop for LiveHarness {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn pixel_at(frame: &PaintFrame, x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * frame.width + x) * 4) as usize;
    frame.pixels[idx..idx + 4].try_into().unwrap()
}

fn center_lines_ready(frame: &PaintFrame) -> bool {
    // The fixture uses 1 CSS px hairlines at 50% of each axis. Allow
    // subpixel rounding through 2x output scaling and 125% zoom.
    let ink = [0x35, 0x3b, 0x21, 0xff];
    let near_center = |size: u32| (size / 2).saturating_sub(2)..(size / 2 + 4).min(size);
    near_center(frame.width).any(|x| pixel_at(frame, x, frame.height * 3 / 4) == ink)
        && near_center(frame.height).any(|y| pixel_at(frame, frame.width * 3 / 4, y) == ink)
}

fn assert_corner_colors(frame: &PaintFrame) {
    // BGRA bytes for #e04040 (TL), #40b050 (TR), #3070e0 (BL), #d8a020 (BR).
    let inset = 4.min(frame.width / 4).min(frame.height / 4);
    assert_eq!(
        pixel_at(frame, inset, inset),
        [0x40, 0x40, 0xe0, 0xff],
        "top-left corner color mismatch in {}x{}",
        frame.width,
        frame.height
    );
    assert_eq!(
        pixel_at(frame, frame.width - 1 - inset, inset),
        [0x50, 0xb0, 0x40, 0xff],
        "top-right corner color mismatch in {}x{}",
        frame.width,
        frame.height
    );
    assert_eq!(
        pixel_at(frame, inset, frame.height - 1 - inset),
        [0xe0, 0x70, 0x30, 0xff],
        "bottom-left corner color mismatch in {}x{}",
        frame.width,
        frame.height
    );
    assert_eq!(
        pixel_at(frame, frame.width - 1 - inset, frame.height - 1 - inset),
        [0x20, 0xa0, 0xd8, 0xff],
        "bottom-right corner color mismatch in {}x{}",
        frame.width,
        frame.height
    );
}

#[test]
fn fixed_creation_scales_match_expected_pixels_and_dpr() {
    for (w, h, scale, exp_w, exp_h, exp_dpr) in [
        (800, 600, 1.0_f32, 800_u32, 600_u32, "dpr=1 "),
        (800, 600, 1.25_f32, 1000, 750, "dpr=1.25 "),
        (800, 600, 2.0_f32, 1600, 1200, "dpr=2 "),
        (777, 533, 1.25_f32, 972, 667, "dpr=1.25 "),
    ] {
        let layout = PageLayout::from_view(1, w, h, scale);
        let mut live = LiveHarness::spawn(Route::Geometry, layout, None, &[]);
        live.wait_committed(Route::Geometry, Duration::from_secs(10));
        let css_w = (exp_w as f32 / scale).round() as u32;
        let css_h = (exp_h as f32 / scale).round() as u32;
        let view = format!("view={css_w}x{css_h} ");
        let frame = live.wait_paint_and_title(1, &[exp_dpr, &view], Duration::from_secs(10));
        assert_eq!(frame.layout_revision, layout.revision);
        assert_eq!(frame.scale_mode, ScaleMode::Exact);
        assert_eq!((frame.width, frame.height), (exp_w, exp_h));
        assert_corner_colors(&frame);
        live.shutdown();
    }
}

#[test]
fn live_scale_transitions_odd_sizes_hit_testing_zoom_and_navigation() {
    let mut layout = PageLayout::new(1, PageBounds::new(40.0, 42.0, 800.0, 600.0), 1.0);
    let mut live = LiveHarness::spawn(Route::Geometry, layout, None, &[]);
    live.wait_committed(Route::Geometry, Duration::from_secs(10));
    let f1 = live.wait_paint_and_title(1, &["dpr=1 ", "view=800x600 "], Duration::from_secs(10));
    assert_eq!((f1.width, f1.height), (800, 600));
    assert_eq!(f1.scale_mode, ScaleMode::Exact);
    assert_corner_colors(&f1);

    // Move live 1x -> 1.25x -> 2x -> 1x at 100% page zoom.
    for (scale, exp_w, exp_h, dpr) in [
        (1.25_f32, 1000_u32, 750_u32, "dpr=1.25 "),
        (2.0_f32, 1600, 1200, "dpr=2 "),
        (1.0_f32, 800, 600, "dpr=1 "),
    ] {
        layout = layout
            .next(PageBounds::new(40.0, 42.0, 800.0, 600.0), scale)
            .unwrap();
        live.send(Control::Resize(layout));
        let frame = live.wait_paint_and_title(
            layout.revision,
            &[dpr, "view=800x600 "],
            Duration::from_secs(10),
        );
        assert_eq!(frame.layout_revision, layout.revision);
        assert_eq!(frame.scale_mode, ScaleMode::Exact);
        assert_eq!((frame.width, frame.height), (exp_w, exp_h));
        assert_corner_colors(&frame);

        if scale == 2.0 {
            // Retired layout revision pointer input must be ignored.
            live.click_view(1, 8, 8);
            // Click all four corner targets through measured origin subtraction.
            let origin_x = layout.snapped.x;
            let origin_y = layout.snapped.y;
            let w = layout.snapped.width;
            let h = layout.snapped.height;
            live.click(&layout, origin_x + 8.0, origin_y + 8.0);
            live.wait_title(&["hit=tl:1 "], Duration::from_secs(5));
            live.click(&layout, origin_x + w - 8.0, origin_y + 8.0);
            live.wait_title(&["hit=tr:2 "], Duration::from_secs(5));
            live.click(&layout, origin_x + 8.0, origin_y + h - 8.0);
            live.wait_title(&["hit=bl:3 "], Duration::from_secs(5));
            live.click(&layout, origin_x + w - 8.0, origin_y + h - 8.0);
            live.wait_title(&["hit=br:4 "], Duration::from_secs(5));
        }
    }

    // Odd view size (777x533) across 1x -> 1.25x -> 2x -> 1x.
    for (scale, exp_w, exp_h, dpr) in [
        (1.0_f32, 777_u32, 533_u32, "dpr=1 "),
        (1.25_f32, 972, 667, "dpr=1.25 "),
        (2.0_f32, 1554, 1066, "dpr=2 "),
        (1.0_f32, 777, 533, "dpr=1 "),
    ] {
        layout = PageLayout::from_view(layout.revision + 1, 777, 533, scale);
        live.send(Control::Resize(layout));
        let css_w = (exp_w as f32 / scale).round() as u32;
        let css_h = (exp_h as f32 / scale).round() as u32;
        let view = format!("view={css_w}x{css_h} ");
        let frame =
            live.wait_paint_and_title(layout.revision, &[dpr, &view], Duration::from_secs(10));
        assert_eq!(frame.layout_revision, layout.revision);
        assert_eq!(frame.scale_mode, ScaleMode::Exact);
        assert_eq!((frame.width, frame.height), (exp_w, exp_h));
        assert_corner_colors(&frame);
    }

    // Verify text selection and editing inside the input field.
    live.click_view(layout.revision, 100, 68);
    // Select all (Ctrl+A) and replace with typed text.
    live.send(Control::Input {
        document: live.document,
        layout_revision: layout.revision,
        input: Input::Edit(omasium::EditCommand::SelectAll),
    });
    live.wait_title(&["sel=0:19 "], Duration::from_secs(5));
    live.send(Control::Input {
        document: live.document,
        layout_revision: layout.revision,
        input: Input::Ime(omasium::ImeCommand::CommitText {
            text: "X".into(),
            replacement_range: None,
            relative_cursor_pos: 0,
        }),
    });
    live.wait_title(&["sel=1:1 ", "val=X"], Duration::from_secs(5));

    // Keep page zoom (125%) independent of output scale across 1x -> 1.25x -> 2x -> 1x.
    layout = PageLayout::from_view(layout.revision + 1, 800, 600, 1.0);
    live.send(Control::Resize(layout));
    live.wait_paint_and_title(
        layout.revision,
        &["dpr=1 ", "view=800x600 "],
        Duration::from_secs(10),
    );

    live.send(Control::SetZoom(zoom_level_for_factor(1.25)));
    live.wait_title(&["dpr=1.25 ", "view=640x480 "], Duration::from_secs(5));

    for (scale, exp_w, exp_h, dpr) in [
        (1.25_f32, 1000_u32, 750_u32, "dpr=1.5625 "),
        (2.0_f32, 1600, 1200, "dpr=2.5 "),
        (1.0_f32, 800, 600, "dpr=1.25 "),
    ] {
        layout = PageLayout::from_view(layout.revision + 1, 800, 600, scale);
        live.send(Control::Resize(layout));
        let frame = live.wait_paint_and_title(
            layout.revision,
            &[dpr, "view=640x480 "],
            Duration::from_secs(10),
        );
        assert_eq!(frame.layout_revision, layout.revision);
        assert_eq!(frame.scale_mode, ScaleMode::Exact);
        assert_eq!((frame.width, frame.height), (exp_w, exp_h));
        assert_corner_colors(&frame);
    }

    // Navigation increments document ID and paints the new local document.
    live.send(Control::Navigate(Route::Journal));
    live.wait_committed(Route::Journal, Duration::from_secs(10));
    assert_eq!(live.document, 2);
    let journal = live.wait_paint_and_title(
        layout.revision,
        &["Following the Scheldt"],
        Duration::from_secs(10),
    );
    assert_eq!(journal.document, 2);
    assert_eq!((journal.width, journal.height), (800, 600));
    live.shutdown();
}

struct PrivateSway {
    child: Child,
    runtime: tempfile::TempDir,
}

impl PrivateSway {
    fn start() -> Option<Self> {
        if Command::new("sway")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return None;
        }
        let runtime = tempfile::Builder::new()
            .prefix("omasium-wl.")
            .tempdir_in("/tmp")
            .unwrap();
        let dir = runtime.path();
        let conf = dir.join("sway.conf");
        std::fs::write(
            &conf,
            "output * mode 960x640 scale 1\nxwayland disable\ndefault_border none\n",
        )
        .unwrap();
        let mut cmd = Command::new("sway");
        for key in [
            "SWAYSOCK",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "HYPRLAND_INSTANCE_SIGNATURE",
        ] {
            cmd.env_remove(key);
        }
        let child = cmd
            .args(["--unsupported-gpu", "-c"])
            .arg(&conf)
            .env("HOME", dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/unused", dir.display()),
            )
            .env("XDG_CURRENT_DESKTOP", "sway")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let sock = dir.join("wayland-1");
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if std::fs::metadata(&sock)
                .map(|m| m.file_type().is_socket())
                .unwrap_or(false)
            {
                return Some(Self { child, runtime });
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut this = Self { child, runtime };
        let _ = this.child.kill();
        let _ = this.child.wait();
        panic!("private headless sway failed to create wayland-1");
    }

    fn runtime_dir(&self) -> PathBuf {
        self.runtime.path().to_path_buf()
    }
}

impl Drop for PrivateSway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn wayland_osr_scale_fix_and_fallback_on_private_sway() {
    let Some(sway) = PrivateSway::start() else {
        eprintln!("skipping private Wayland test: sway not installed");
        return;
    };
    let runtime = sway.runtime_dir();

    // 1. With --disable-features=WaylandFractionalScaleV1 (our engine.rs fix),
    //    Wayland OSR honors CefRenderHandler::GetScreenInfo().device_scale_factor.
    let mut layout = PageLayout::from_view(1, 800, 600, 2.0);
    let mut fixed = LiveHarness::spawn(
        Route::Geometry,
        layout,
        Some((&runtime, "wayland-1")),
        &["--disable-features=WaylandFractionalScaleV1"],
    );
    fixed.wait_committed(Route::Geometry, Duration::from_secs(12));
    let f2x = fixed.wait_paint_and_title(1, &["dpr=2 ", "view=800x600 "], Duration::from_secs(12));
    assert_eq!(f2x.layout_revision, 1);
    assert_eq!(f2x.scale_mode, ScaleMode::Exact);
    assert_eq!((f2x.width, f2x.height), (1600, 1200));
    assert_corner_colors(&f2x);

    layout = PageLayout::from_view(2, 800, 600, 1.25);
    fixed.send(Control::Resize(layout));
    let f125 =
        fixed.wait_paint_and_title(2, &["dpr=1.25 ", "view=800x600 "], Duration::from_secs(12));
    assert_eq!(f125.layout_revision, 2);
    assert_eq!(f125.scale_mode, ScaleMode::Exact);
    assert_eq!((f125.width, f125.height), (1000, 750));
    assert_corner_colors(&f125);

    layout = PageLayout::from_view(3, 777, 533, 1.25);
    fixed.send(Control::Resize(layout));
    let fodd =
        fixed.wait_paint_and_title(3, &["dpr=1.25 ", "view=778x534 "], Duration::from_secs(12));
    assert_eq!(fodd.layout_revision, 3);
    assert_eq!(fodd.scale_mode, ScaleMode::Exact);
    assert_eq!((fodd.width, fodd.height), (972, 667));
    assert_corner_colors(&fodd);
    fixed.shutdown();

    // 2. Without the WaylandFractionalScaleV1 fix, Chromium overrides scale to 1.0
    //    on Wayland compositors advertising wp_fractional_scale_manager_v1. Verify
    //    that the software fallback stays usable and flags FallbackLogical.
    let fb_layout = PageLayout::from_view(1, 800, 600, 2.0);
    let mut fallback = LiveHarness::spawn(
        Route::Geometry,
        fb_layout,
        Some((&runtime, "wayland-1")),
        &[],
    );
    fallback.wait_committed(Route::Geometry, Duration::from_secs(12));
    let frame = fallback.wait_paint_and_title(1, &["view=800x600 "], Duration::from_secs(12));
    if frame.scale_mode == ScaleMode::FallbackLogical {
        assert_eq!((frame.width, frame.height), (800, 600));
        assert!(
            fallback.last_title.contains("dpr=1 "),
            "{}",
            fallback.last_title
        );
        // Logical hit testing still works during fallback.
        fallback.click_view(1, 8, 8);
        fallback.wait_title(&["hit=tl:1 "], Duration::from_secs(5));
    } else {
        // Compositor did not advertise wp_fractional_scale_manager_v1.
        assert_eq!((frame.width, frame.height), (1600, 1200));
    }
    fallback.shutdown();
}
