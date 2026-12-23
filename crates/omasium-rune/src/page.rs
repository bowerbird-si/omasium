//! Pointer, wheel and keyboard input for the page on screen.
//!
//! Routing, capture and scroll physics are Omasium's (`omasium::pointer`), so both shells send the
//! helper the same events for the same gesture. What differs is where they come from: Rune's
//! handlers give element-local points, and Wayland sends no momentum, so a thread paces the coast.
use crate::engine::HostSender;
use omasium::geometry::PopupPlacement;
use omasium::pointer::{
    GesturePhase, KineticNext, KineticScroller, KineticWheelEvent, PointerButton, PointerEventOut,
    PointerRouter, PopupTracker, RoutingContext, ScrollUnits, WheelInput,
};
use omasium::{Control, Input, PageLayout};
use rune::Drag;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Rune multiplies a Wayland finger axis by 12, GPUI by 3; Omasium's scroll physics are tuned to
/// GPUI's. Undoing the difference keeps one finger-width the same page distance in both shells.
const FINGER_GAIN: f32 = 3.0 / 12.0;
/// One wheel notch in page pixels, as the GPUI shell sends it (three 40 px lines).
const NOTCH_PIXELS: f32 = 120.0;

pub struct Page {
    pub host: Option<HostSender>,
    pub view: Option<u64>,
    pub document: u64,
    pub layout: PageLayout,
    pub popup: PopupTracker,
    pub interval: Duration,
    router: PointerRouter,
    kinetic: KineticScroller,
}

impl Page {
    fn context(&self) -> RoutingContext {
        RoutingContext {
            overlay_open: false,
            geometry: self.layout,
            popup: self.popup.placement(&self.layout),
        }
    }

    /// Element-local points as the window points the router works in.
    fn window(&self, x: f32, y: f32) -> (f32, f32) {
        (self.layout.snapped.x + x, self.layout.snapped.y + y)
    }

    pub fn send(&self, input: Input) {
        let (Some(host), Some(view)) = (&self.host, self.view) else {
            return;
        };
        // Before the first commit the helper has no document to route input to.
        if self.document == 0 {
            return;
        }
        host.send_view(
            view,
            Control::Input {
                document: self.document,
                layout_revision: self.layout.revision,
                input,
            },
        );
    }

    fn emit(&self, events: impl IntoIterator<Item = PointerEventOut>) {
        for event in events {
            match event {
                PointerEventOut::Input {
                    x,
                    y,
                    modifiers,
                    action,
                } => {
                    self.send(Input::Pointer {
                        x,
                        y,
                        modifiers,
                        action,
                    });
                }
                PointerEventOut::CancelCapture => {
                    if let (Some(host), Some(view)) = (&self.host, self.view) {
                        host.send_view(view, Control::CancelCapture);
                    }
                }
            }
        }
    }

    pub fn moved(&mut self, x: f32, y: f32, mods: u32) {
        let (x, y) = self.window(x, y);
        let context = self.context();
        let out =
            self.router
                .on_mouse_move(x, y, self.router.held_buttons().primary(), mods, context);
        self.emit(out);
    }

    pub fn left(&mut self, mods: u32) {
        let layout = self.layout;
        // Just outside the page: the router only wants to know the pointer is gone.
        let out = self.router.on_mouse_exit(
            layout.snapped.x - 1.0,
            layout.snapped.y - 1.0,
            mods,
            &layout,
        );
        self.emit(out);
    }

    pub fn pressed(&mut self, drag: &Drag, button: PointerButton, mods: u32) {
        self.stop_scroll();
        let (x, y) = self.window(drag.x, drag.y);
        let context = self.context();
        let (_, out) = self
            .router
            .on_mouse_down(x, y, button, drag.clicks as i32, mods, context);
        self.emit(out);
    }

    pub fn released(&mut self, drag: &Drag, button: PointerButton, mods: u32) {
        let (x, y) = self.window(drag.x, drag.y);
        let context = self.context();
        let out = self
            .router
            .on_mouse_up(x, y, button, drag.clicks as i32, mods, context);
        self.emit(out);
    }

    fn wheel_events(&mut self, events: Vec<KineticWheelEvent>) {
        let context = self.context();
        for event in events {
            let out = self.router.on_wheel(
                event.window_x,
                event.window_y,
                event.wheel,
                event.modifiers,
                context,
            );
            self.emit(out);
        }
    }

    /// Ends any coast where it is.
    pub fn stop_scroll(&mut self) {
        let events = self.kinetic.cancel();
        self.wheel_events(events);
    }

    /// Points the input at another tab or document. Held buttons and momentum belong to the old one.
    pub fn retarget(&mut self, view: Option<u64>, document: u64, popup: PopupTracker) {
        if self.view != view {
            self.stop_scroll();
            let out = self.router.cancel_capture();
            self.emit(out);
            self.router.reset_document();
        } else if self.document != document {
            self.kinetic.reset();
            self.router.reset_document();
        }
        (self.view, self.document, self.popup) = (view, document, popup);
    }

    pub fn popup_placement(&self) -> Option<PopupPlacement> {
        self.popup.placement(&self.layout)
    }
}

/// The page's input state, shared with the thread that paces its inertia.
#[derive(Clone)]
pub struct PageInput(Arc<(Mutex<Page>, Condvar)>);

impl PageInput {
    pub fn new(layout: PageLayout, fps: u32) -> Self {
        let page = Page {
            host: None,
            view: None,
            document: 0,
            layout,
            popup: PopupTracker::default(),
            interval: Duration::from_secs_f64(1.0 / f64::from(fps.max(1))),
            router: PointerRouter::default(),
            kinetic: KineticScroller::default(),
        };
        Self(Arc::new((Mutex::new(page), Condvar::new())))
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut Page) -> R) -> R {
        f(&mut self.0.0.lock().unwrap())
    }

    pub fn wheel(&self, wheel: &rune::WheelEvent, mods: u32) {
        let mut page = self.0.0.lock().unwrap();
        let (x, y) = page.window(wheel.x, wheel.y);
        if !wheel.precise {
            page.stop_scroll();
            let context = page.context();
            let ticks = |lines: Option<f32>, points: f32| {
                lines.unwrap_or(if points == 0.0 { 0.0 } else { points.signum() })
            };
            let (tx, ty) = (ticks(wheel.ticks_x, wheel.dx), ticks(wheel.ticks, wheel.dy));
            if (tx, ty) == (0.0, 0.0) {
                return;
            }
            let input = WheelInput {
                dx: tx * NOTCH_PIXELS,
                dy: ty * NOTCH_PIXELS,
                ticks_x: tx,
                ticks_y: ty,
                units: ScrollUnits::Pixel,
                phase: GesturePhase::None,
                momentum: GesturePhase::None,
            };
            let out = page.router.on_wheel(x, y, input, mods, context);
            page.emit(out);
            return;
        }
        let phase = match wheel.phase {
            _ if wheel.cancelled => GesturePhase::Cancelled,
            rune::GesturePhase::Began => GesturePhase::Began,
            rune::GesturePhase::Ended => GesturePhase::Ended,
            _ => GesturePhase::Changed,
        };
        let (events, next) = page.kinetic.on_pixel_scroll(
            Instant::now(),
            x,
            y,
            wheel.dx * FINGER_GAIN,
            wheel.dy * FINGER_GAIN,
            phase,
            mods,
        );
        page.wheel_events(events);
        drop(page);
        if next != KineticNext::Idle {
            self.0.1.notify_one();
        }
    }

    /// Paces lift detection and the coast. The UI thread stays asleep meanwhile: only new page
    /// frames wake it. The thread sleeps untimed between gestures and ends with the process.
    pub fn spawn_inertia(&self) {
        let shared = Arc::clone(&self.0);
        std::thread::Builder::new()
            .name("rune-inertia".into())
            .spawn(move || {
                let (page, scrolled) = &*shared;
                let mut page = page.lock().unwrap();
                loop {
                    if !page.kinetic.is_active() {
                        page = scrolled.wait(page).unwrap();
                        continue;
                    }
                    let interval = page.interval;
                    let (events, next) = page.kinetic.tick(Instant::now(), interval);
                    page.wheel_events(events);
                    if let KineticNext::Wait(delay) = next {
                        drop(page);
                        std::thread::sleep(delay.min(interval));
                        page = shared.0.lock().unwrap();
                    }
                }
            })
            .expect("spawn inertia thread");
    }
}

pub fn button(button: rune::PointerButton) -> Option<PointerButton> {
    Some(match button {
        rune::PointerButton::Primary => PointerButton::Left,
        rune::PointerButton::Secondary => PointerButton::Right,
        rune::PointerButton::Middle => PointerButton::Middle,
        rune::PointerButton::Back => PointerButton::Back,
        rune::PointerButton::Forward => PointerButton::Forward,
        _ => return None,
    })
}
