#![cfg(feature = "cef")]

use std::io::{self, BufReader, Read};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use omasium::geometry::{LogicalRect, PageBounds, PageGeometry};
use omasium::pointer::{
    CursorKind, GestureKind, GesturePhase, KineticNext, KineticScroller, LayerHit, PointerButton,
    PointerEventOut, PointerRouter, PopupTracker, RoutingContext, ScrollUnits, WheelInput,
};
use omasium::{Control, Event, Input, Route, Update, pixel_bytes, receive, send};
use serde_json::Value;

const HELPER: &str = env!("CARGO_BIN_EXE_omasium-cef");

struct HelperEvent {
    event: Event,
    pixels: Vec<u8>,
}

struct LiveHarness {
    socket: UnixStream,
    child: Child,
    rx: Receiver<HelperEvent>,
    _profile: tempfile::TempDir,
    document: u64,
    painted: bool,
    geometry: PageGeometry,
    popup: PopupTracker,
    popup_paints: usize,
    popup_shows: usize,
    popup_hides: usize,
    last_popup_id: u64,
    last_popup_rect: Option<LogicalRect>,
    cursors: Vec<CursorKind>,
    fullscreen: bool,
    controls: Option<Value>,
    committed: Vec<Route>,
}

impl LiveHarness {
    fn start(route: Route, bounds: PageBounds, scale: f32) -> Self {
        let geometry = PageGeometry::new(1, bounds, scale);
        let home = tempfile::Builder::new()
            .prefix("omasium-test-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = home.path();
        let (socket, peer) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        send(&socket, &(route.clone(), geometry)).unwrap();

        let child = Command::new(Path::new(HELPER))
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("LANGUAGE", "en_US")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("LD_LIBRARY_PATH")
            .args([
                "--live",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--no-first-run",
                "--ozone-platform=headless",
                "--disable-gpu",
            ])
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(msg) = read_message(&mut reader) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });

        let mut harness = Self {
            socket,
            child,
            rx,
            _profile: home,
            document: 0,
            painted: false,
            geometry,
            popup: PopupTracker::default(),
            popup_paints: 0,
            popup_shows: 0,
            popup_hides: 0,
            last_popup_id: 0,
            last_popup_rect: None,
            cursors: Vec::new(),
            fullscreen: false,
            controls: None,
            committed: Vec::new(),
        };

        harness.wait_until(
            Duration::from_secs(12),
            |h| h.document >= 1 && h.painted && (route != Route::Controls || h.controls.is_some()),
            "initial document commit and paint",
        );
        harness
    }

    fn send(&self, cmd: Control) {
        send(&self.socket, &cmd).unwrap();
    }

    fn send_out(&self, out: PointerEventOut) {
        match out {
            PointerEventOut::Input {
                x,
                y,
                modifiers,
                action,
            } => self.send(Control::Input {
                document: self.document,
                layout_revision: self.geometry.revision,
                input: Input::Pointer {
                    x,
                    y,
                    modifiers,
                    action,
                },
            }),
            PointerEventOut::CancelCapture => self.send(Control::CancelCapture),
        }
    }

    fn routing(&self, overlay_open: bool) -> RoutingContext {
        RoutingContext {
            overlay_open,
            geometry: self.geometry,
            popup: self.popup.placement(&self.geometry),
        }
    }

    fn apply(&mut self, msg: HelperEvent) {
        let ev = msg.event;
        if ev.document < self.document {
            return;
        }
        match ev.kind {
            Update::Committed(route) => {
                self.document = ev.document;
                self.painted = false;
                self.popup.clear();
                self.committed.push(route);
            }
            Update::Title(title) => {
                if ev.document == self.document
                    && let Some(json) = title.strip_prefix("controls:")
                    && let Ok(val) = serde_json::from_str::<Value>(json)
                {
                    self.controls = Some(val);
                }
            }
            Update::Cursor(cursor) => {
                if ev.document == self.document {
                    self.cursors.push(cursor);
                }
            }
            Update::Fullscreen(fs) => {
                if ev.document == self.document {
                    self.fullscreen = fs;
                }
            }
            Update::Paint { .. } => {
                if ev.document == self.document && !msg.pixels.is_empty() {
                    self.painted = true;
                }
            }
            Update::PopupShow { popup_id, visible } => {
                if ev.document != self.document {
                    return;
                }
                self.popup.on_show(popup_id, visible);
                if visible {
                    self.popup_shows += 1;
                    self.last_popup_id = popup_id;
                } else {
                    self.popup_hides += 1;
                }
            }
            Update::PopupRect { popup_id, rect } => {
                if ev.document == self.document && self.popup.on_rect(popup_id, rect) {
                    self.last_popup_rect = Some(rect);
                }
            }
            Update::PopupPaint {
                popup_id,
                rect,
                width,
                height,
            } => {
                if ev.document == self.document
                    && self.popup.accepts_paint(popup_id, rect)
                    && width > 0
                    && height > 0
                    && !msg.pixels.is_empty()
                {
                    self.popup_paints += 1;
                    self.last_popup_rect = Some(rect);
                }
            }
            Update::Address(_)
            | Update::Loading { .. }
            | Update::Selection(_)
            | Update::CompositionRange(_)
            | Update::TextInputState(_)
            | Update::ClipboardText(_)
            | Update::A11yTree(_)
            | Update::A11yLocations(_)
            | Update::A11yActionResult(_) => {}
            Update::Failed(err) => panic!("helper failed: {err}"),
            Update::RendererExited(code) => panic!("renderer exited: {code}"),
        }
    }

    fn drain_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(rem.min(Duration::from_millis(25))) {
                Ok(msg) => self.apply(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn wait_until(&mut self, timeout: Duration, mut pred: impl FnMut(&Self) -> bool, desc: &str) {
        let deadline = Instant::now() + timeout;
        while !pred(self) {
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for {desc}; controls={:?}, cursors={:?}, popup_visible={}, popup_rect={:?}, popup_paints={}",
                self.controls,
                self.cursors,
                self.popup.is_visible(),
                self.last_popup_rect,
                self.popup_paints
            );
            let rem = deadline.saturating_duration_since(now);
            match self.rx.recv_timeout(rem.min(Duration::from_millis(50))) {
                Ok(msg) => self.apply(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("helper disconnected while waiting for {desc}");
                }
            }
        }
    }

    fn metric_i64(&self, key: &str) -> i64 {
        self.controls
            .as_ref()
            .and_then(|v| v.get(key))
            .and_then(Value::as_i64)
            .unwrap_or_default()
    }

    fn metric_f64(&self, key: &str) -> f64 {
        self.controls
            .as_ref()
            .and_then(|v| v.get(key))
            .and_then(Value::as_f64)
            .unwrap_or_default()
    }

    fn metric_str(&self, key: &str) -> &str {
        self.controls
            .as_ref()
            .and_then(|v| v.get(key))
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    fn click(
        &mut self,
        router: &mut PointerRouter,
        page_x: f32,
        page_y: f32,
        button: PointerButton,
        count: i32,
    ) {
        let wx = self.geometry.snapped.x + page_x;
        let wy = self.geometry.snapped.y + page_y;
        let ctx = self.routing(false);
        let (_, down) = router.on_mouse_down(wx, wy, button, count, 0, ctx);
        if let Some(out) = down {
            self.send_out(out);
        }
        let up = router.on_mouse_up(wx, wy, button, count, 0, ctx);
        if let Some(out) = up {
            self.send_out(out);
        }
    }

    fn move_to(&mut self, router: &mut PointerRouter, page_x: f32, page_y: f32) {
        let wx = self.geometry.snapped.x + page_x;
        let wy = self.geometry.snapped.y + page_y;
        let pressed = router.held_buttons().primary();
        let ctx = self.routing(false);
        for out in router.on_mouse_move(wx, wy, pressed, 0, ctx) {
            self.send_out(out);
        }
    }
}

impl Drop for LiveHarness {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

fn read_message(input: &mut impl Read) -> io::Result<HelperEvent> {
    let event: Event = receive(&mut *input)?;
    let mut pixels = vec![];
    if let Update::Paint { width, height, .. } | Update::PopupPaint { width, height, .. } =
        event.kind
    {
        pixels.resize(pixel_bytes(width, height)?, 0);
        input.read_exact(&mut pixels)?;
    }
    Ok(HelperEvent { event, pixels })
}

#[test]
fn controls_fixture_targets_buttons_multiclick_hover_cursors_wheel_and_gestures() {
    // Simulate a 200px left rail and 42px top bar so measured bounds translation is exercised.
    let bounds = PageBounds::new(200.0, 42.0, 800.0, 600.0);
    let mut h = LiveHarness::start(Route::Controls, bounds, 1.0);
    let mut router = PointerRouter::default();

    // 1. Click consumed by browser overlay changes NONE of the page targets.
    let wx = bounds.x + 80.0;
    let wy = bounds.y + 40.0;
    let (hit, out) = router.on_mouse_down(wx, wy, PointerButton::Left, 1, 0, h.routing(true));
    assert_eq!(hit, LayerHit::Overlay);
    assert!(out.is_none());
    router.suppress_until_release(PointerButton::Left);
    assert!(
        router
            .on_mouse_move(wx + 2.0, wy, Some(PointerButton::Left), 0, h.routing(false))
            .is_empty()
    );
    assert!(
        router
            .on_mouse_up(wx + 2.0, wy, PointerButton::Left, 1, 0, h.routing(false))
            .is_none()
    );
    h.drain_for(Duration::from_millis(150));
    assert_eq!(h.metric_i64("a"), 0);
    assert_eq!(h.metric_i64("b"), 0);

    // 2. Single click hits exactly one intended target (A then B).
    h.click(&mut router, 80.0, 40.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("a") == 1,
        "target A single click",
    );
    assert_eq!(h.metric_i64("b"), 0);

    h.click(&mut router, 240.0, 40.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("b") == 1,
        "target B single click",
    );
    assert_eq!(h.metric_i64("a"), 1);

    // 3. Multi-click (double and triple click) on Target A.
    h.click(&mut router, 80.0, 40.0, PointerButton::Left, 1);
    h.click(&mut router, 80.0, 40.0, PointerButton::Left, 2);
    h.click(&mut router, 80.0, 40.0, PointerButton::Left, 3);
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("aDbl") >= 1 && h.metric_i64("aTriple") >= 1,
        "double and triple click on target A",
    );

    // 4. Middle and right mouse buttons (with suppressed native context menu).
    h.click(&mut router, 80.0, 40.0, PointerButton::Middle, 1);
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("aMid") == 1,
        "middle click on target A",
    );
    h.click(&mut router, 80.0, 40.0, PointerButton::Right, 1);
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("aRight") == 1 && h.metric_i64("ctx") == 1,
        "right click and contextmenu on target A",
    );

    // 5. Hover, leave and CSS cursor changes reported via CEF DisplayHandler.
    h.move_to(&mut router, 390.0, 40.0); // #hover-zone (cursor: pointer)
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("hoverIn") == 1 && h.cursors.contains(&CursorKind::Pointer),
        "hover enter and pointer cursor",
    );
    h.move_to(&mut router, 540.0, 40.0); // #cursor-cross (cursor: crosshair)
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("hoverOut") == 1 && h.cursors.contains(&CursorKind::Crosshair),
        "hover leave and crosshair cursor",
    );
    h.move_to(&mut router, 680.0, 40.0); // #cursor-resize (cursor: ew-resize)
    h.wait_until(
        Duration::from_secs(4),
        |h| h.cursors.contains(&CursorKind::ResizeEW),
        "ew-resize cursor",
    );
    h.move_to(&mut router, 680.0, 100.0); // #cursor-denied (cursor: not-allowed)
    h.wait_until(
        Duration::from_secs(4),
        |h| h.cursors.contains(&CursorKind::NotAllowed),
        "not-allowed cursor",
    );
    h.move_to(&mut router, 400.0, 120.0); // #select-text (cursor: text)
    h.wait_until(
        Duration::from_secs(4),
        |h| h.cursors.contains(&CursorKind::Text),
        "text cursor",
    );

    // 6. High-precision fractional wheel scroll.
    let wheel_x = bounds.x + 120.0;
    let wheel_y = bounds.y + 270.0;
    for (phase, dy) in [
        (GesturePhase::Began, -24.5),
        (GesturePhase::Changed, -37.25),
        (GesturePhase::Ended, 0.0),
    ] {
        if let Some(out) = router.on_wheel(
            wheel_x,
            wheel_y,
            WheelInput {
                dx: 0.0,
                dy,
                ticks_x: 0.0,
                ticks_y: dy / 120.0,
                units: ScrollUnits::PrecisePixel,
                phase,
                momentum: GesturePhase::None,
            },
            0,
            h.routing(false),
        ) {
            h.send_out(out);
        }
    }
    h.wait_until(
        Duration::from_secs(4),
        |h| {
            h.metric_i64("wheel") >= 2
                && h.metric_f64("wheelDy") > 50.0
                && h.metric_i64("scrollTop") > 0
        },
        "high-precision wheel delta and scrollTop",
    );

    // 6b. Kinetic scroll inertia (finger flick -> Ended -> momentum Began/Changed/Ended).
    let scroll_before_kinetic = h.metric_i64("scrollTop");
    let mut kinetic = KineticScroller::default();
    let t0 = Instant::now();
    let frame = Duration::from_micros(8333);
    for i in 0..4u64 {
        let (events, _) = kinetic.on_pixel_scroll(
            t0 + Duration::from_millis(i * 8),
            wheel_x,
            wheel_y,
            0.0,
            -14.0,
            GesturePhase::Changed,
            0,
        );
        for ev in events {
            if let Some(out) = router.on_wheel(
                ev.window_x,
                ev.window_y,
                ev.wheel,
                ev.modifiers,
                h.routing(false),
            ) {
                h.send_out(out);
            }
        }
    }
    let mut now = t0 + Duration::from_millis(60);
    let mut next = KineticNext::Wait(Duration::ZERO);
    let mut momentum_ticks = 0usize;
    while let KineticNext::Wait(delay) = next {
        now += delay;
        let (events, n) = kinetic.tick(now, frame);
        next = n;
        for ev in events {
            if ev.wheel.momentum == GesturePhase::Began
                || ev.wheel.momentum == GesturePhase::Changed
            {
                momentum_ticks += 1;
            }
            if let Some(out) = router.on_wheel(
                ev.window_x,
                ev.window_y,
                ev.wheel,
                ev.modifiers,
                h.routing(false),
            ) {
                h.send_out(out);
            }
        }
    }
    assert!(momentum_ticks >= 10, "expected kinetic momentum ticks");
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("scrollTop") > scroll_before_kinetic + 100,
        "kinetic scroll inertia advances scrollTop in Chromium",
    );

    // 7. Touchpad pinch gesture dispatches through CEF SendGestureEvent.
    for kind in [
        GestureKind::PinchBegin,
        GestureKind::PinchUpdate { scale: 1.25 },
        GestureKind::PinchEnd,
    ] {
        if let Some(out) = router.on_gesture(wheel_x, wheel_y, kind, 0, h.routing(false)) {
            h.send_out(out);
        }
    }
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("ctrlWheel") >= 1,
        "touchpad pinch gesture wheel dispatch",
    );

    // 8. CSS <dialog> is part of the main page (does not open a CEF popup).
    let popups_before = h.popup_shows;
    h.click(&mut router, 460.0, 230.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("dlg") == 1,
        "CSS dialog open",
    );
    assert_eq!(h.popup_shows, popups_before);
    // Close CSS dialog by clicking its button (centered modal, hit Enter via close button click or Esc).
    h.send(Control::Input {
        document: h.document,
        layout_revision: h.geometry.revision,
        input: Input::Key(omasium::KeyInput {
            down: true,
            key: "escape".into(),
            text: String::new(),
            modifiers: 0,
            emit_char: false,
            repeat: false,
            native_key_code: 0,
        }),
    });
    h.drain_for(Duration::from_millis(120));

    // 9. target=_blank link is suppressed (kept distinct from CEF popup widget).
    let doc_before = h.document;
    h.click(&mut router, 640.0, 334.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("blank") == 1,
        "target=_blank link click",
    );
    h.drain_for(Duration::from_millis(150));
    assert_eq!(h.document, doc_before);
    assert_eq!(h.popup_shows, popups_before);
}

#[test]
fn drag_crossing_rail_selection_and_capture_cancellation() {
    let bounds = PageBounds::new(200.0, 42.0, 800.0, 600.0);
    let mut h = LiveHarness::start(Route::Controls, bounds, 1.0);
    let mut router = PointerRouter::default();

    // 1. Captured drag starts on #drag-pad, crosses left rail (negative page X), and finishes outside page.
    let start_x = bounds.x + 120.0;
    let start_y = bounds.y + 130.0;
    let (hit, down) = router.on_mouse_down(
        start_x,
        start_y,
        PointerButton::Left,
        1,
        0,
        h.routing(false),
    );
    assert_eq!(hit, LayerHit::Page);
    h.send_out(down.unwrap());
    assert!(router.is_captured());

    // Drag into the left rail at window x = 80 (page x = -120).
    for wx in [bounds.x + 40.0, bounds.x - 40.0, bounds.x - 120.0] {
        for out in router.on_mouse_move(
            wx,
            start_y + 10.0,
            Some(PointerButton::Left),
            0,
            h.routing(false),
        ) {
            h.send_out(out);
        }
    }
    let up = router
        .on_mouse_up(
            bounds.x - 120.0,
            start_y + 10.0,
            PointerButton::Left,
            1,
            0,
            h.routing(false),
        )
        .unwrap();
    h.send_out(up);
    assert!(!router.is_captured());

    h.wait_until(
        Duration::from_secs(4),
        |h| {
            h.metric_i64("dragDown") == 1
                && h.metric_i64("dragMoves") >= 1
                && h.metric_i64("dragUp") == 1
        },
        "captured drag crossing rail",
    );
    assert!(
        h.metric_i64("dragMinX") <= -120,
        "expected negative page X <= -120 when crossing rail, got {}",
        h.metric_i64("dragMinX")
    );

    // 2. Text selection drag inside #select-text.
    let sel_y = bounds.y + 102.0;
    let (_, down) = router.on_mouse_down(
        bounds.x + 332.0,
        sel_y,
        PointerButton::Left,
        1,
        0,
        h.routing(false),
    );
    h.send_out(down.unwrap());
    for page_x in [380.0, 440.0, 510.0] {
        for out in router.on_mouse_move(
            bounds.x + page_x,
            sel_y,
            Some(PointerButton::Left),
            0,
            h.routing(false),
        ) {
            h.send_out(out);
        }
    }
    let up = router
        .on_mouse_up(
            bounds.x + 510.0,
            sel_y,
            PointerButton::Left,
            1,
            0,
            h.routing(false),
        )
        .unwrap();
    h.send_out(up);
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("selLen") > 0,
        "text selection drag",
    );

    // 3. Drag cancellation when a browser overlay opens mid-drag.
    let (_, down) = router.on_mouse_down(
        start_x,
        start_y,
        PointerButton::Left,
        1,
        0,
        h.routing(false),
    );
    h.send_out(down.unwrap());
    for out in router.on_mouse_move(
        start_x + 20.0,
        start_y,
        Some(PointerButton::Left),
        0,
        h.routing(false),
    ) {
        h.send_out(out);
    }
    assert!(router.is_captured());
    for out in router.on_overlay_opened() {
        h.send_out(out);
    }
    h.send(Control::Focus(false));
    assert!(!router.is_captured());
    h.wait_until(
        Duration::from_secs(4),
        |h| h.metric_i64("dragCancel") >= 1,
        "drag cancelled on overlay open / capture lost",
    );
}

#[test]
fn cef_popup_show_size_paint_relocation_closure_and_navigation_race() {
    for scale in [1.0, 1.25, 2.0] {
        exercise_popup(scale);
    }
}

fn exercise_popup(scale: f32) {
    let bounds = PageBounds::new(0.0, 42.0, 800.0, 600.0);
    let mut h = LiveHarness::start(Route::Controls, bounds, scale);
    let mut router = PointerRouter::default();

    // 1. Open #top-select -> real CEF popup show, size and paint.
    h.click(&mut router, 460.0, 285.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(5),
        |h| h.popup.is_visible() && h.last_popup_rect.is_some() && h.popup_paints >= 1,
        "top select popup show, rect and paint",
    );
    let first_popup_id = h.last_popup_id;
    let placed = h.popup.placement(&h.geometry).unwrap();
    assert!(!placed.clip_rect.is_empty());

    // Click an option inside the popup (second row) using routed popup coordinates.
    let opt_x = placed.clip_rect.x as f32 + (placed.clip_rect.width as f32 * 0.5);
    let opt_y = placed.clip_rect.y as f32 + (placed.clip_rect.height as f32 * 0.45);
    h.move_to(&mut router, opt_x, opt_y);
    h.click(&mut router, opt_x, opt_y, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(5),
        |h| {
            !h.popup.is_visible()
                && h.metric_i64("topSelN") >= 1
                && h.metric_str("topSel") != "alpha"
        },
        "top select option chosen and popup hidden",
    );
    // Hiding invalidates any late paint for the closed popup generation.
    assert!(!h.popup.accepts_paint(first_popup_id, placed.cef_rect));

    // 2. Open #bottom-select right at the bottom edge of the viewport -> clipped/relocated placement.
    let paints_before = h.popup_paints;
    h.click(&mut router, 120.0, 576.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(5),
        |h| {
            h.popup.is_visible()
                && h.popup_paints > paints_before
                && h.popup.placement(&h.geometry).is_some()
        },
        "bottom-edge select popup show and paint",
    );
    let bot_placed = h.popup.placement(&h.geometry).unwrap();
    // Clip rect must stay strictly inside the 800x600 web area.
    assert!(bot_placed.clip_rect.x >= 0);
    assert!(bot_placed.clip_rect.y >= 0);
    assert!(bot_placed.clip_rect.right() <= 800);
    assert!(bot_placed.clip_rect.bottom() <= 600);

    // Choose a different option in the bottom-edge popup.
    let bx = bot_placed.clip_rect.x as f32 + (bot_placed.clip_rect.width as f32 * 0.5);
    let by = bot_placed.clip_rect.y as f32 + (bot_placed.clip_rect.height as f32 * 0.55);
    h.move_to(&mut router, bx, by);
    h.click(&mut router, bx, by, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(5),
        |h| !h.popup.is_visible() && h.metric_i64("botSelN") >= 1 && h.metric_str("botSel") != "b0",
        "bottom-edge select option chosen and popup hidden",
    );

    // 3. Explicit popup dismissal via Control::DismissPopup.
    let paints_before = h.popup_paints;
    h.click(&mut router, 460.0, 285.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(5),
        |h| h.popup.is_visible() && h.popup_paints > paints_before,
        "popup reopened before explicit dismissal",
    );
    h.send(Control::DismissPopup);
    h.wait_until(
        Duration::from_secs(5),
        |h| !h.popup.is_visible(),
        "popup hidden by Control::DismissPopup",
    );

    // 4. Fullscreen entry and exit reported via DisplayHandler::on_fullscreen_mode_change.
    h.click(&mut router, 640.0, 230.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(5),
        |h| h.fullscreen && h.metric_i64("fs") == 1,
        "fullscreen entry",
    );
    h.click(&mut router, 640.0, 230.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(5),
        |h| !h.fullscreen && h.metric_i64("fs") == 0,
        "fullscreen exit",
    );

    // 5. Popup racing a navigation: open popup, immediately navigate to Draft.
    let paints_before = h.popup_paints;
    h.click(&mut router, 460.0, 285.0, PointerButton::Left, 1);
    h.wait_until(
        Duration::from_secs(5),
        |h| h.popup.is_visible() && h.popup_paints > paints_before,
        "popup reopened before navigation race",
    );
    let stale_popup_id = h.last_popup_id;
    let stale_rect = h.last_popup_rect.unwrap();
    h.send(Control::Navigate(Route::Draft));
    h.wait_until(
        Duration::from_secs(8),
        |h| h.document == 2 && h.committed.last() == Some(&Route::Draft) && h.painted,
        "navigation to Draft while popup was open",
    );
    assert!(!h.popup.is_visible());
    assert!(!h.popup.accepts_paint(stale_popup_id, stale_rect));
}
