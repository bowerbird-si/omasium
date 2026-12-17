//! Top-down pointer routing, overlay no-click-through suppression, popup
//! invalidation and drag/selection capture state machine.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::geometry::{LogicalRect, PageGeometry, PopupPlacement};

/// Chromium `cef_event_flags_t` bits shared across the window and CEF helper.
pub const FLAG_SHIFT: u32 = 1 << 1;
pub const FLAG_CONTROL: u32 = 1 << 2;
pub const FLAG_ALT: u32 = 1 << 3;
pub const FLAG_LEFT_BUTTON: u32 = 1 << 4;
pub const FLAG_MIDDLE_BUTTON: u32 = 1 << 5;
pub const FLAG_RIGHT_BUTTON: u32 = 1 << 6;
pub const FLAG_COMMAND: u32 = 1 << 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PointerButton {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

impl PointerButton {
    const fn mask(self) -> u8 {
        match self {
            Self::Left => 1 << 0,
            Self::Middle => 1 << 1,
            Self::Right => 1 << 2,
            Self::Back => 1 << 3,
            Self::Forward => 1 << 4,
        }
    }
}

/// Tracks held pointer buttons so CEF receives accurate post-transition flags
/// across multi-button chords and captured drags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeldButtons(u8);

impl HeldButtons {
    pub fn insert(&mut self, button: PointerButton) {
        self.0 |= button.mask();
    }

    pub fn remove(&mut self, button: PointerButton) {
        self.0 &= !button.mask();
    }

    pub fn contains(self, button: PointerButton) -> bool {
        self.0 & button.mask() != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn clear(&mut self) {
        self.0 = 0;
    }

    pub fn primary(self) -> Option<PointerButton> {
        [
            PointerButton::Left,
            PointerButton::Right,
            PointerButton::Middle,
            PointerButton::Back,
            PointerButton::Forward,
        ]
        .into_iter()
        .find(|&button| self.contains(button))
    }

    pub fn cef_flags(self) -> u32 {
        let mut flags = 0;
        if self.contains(PointerButton::Left) {
            flags |= FLAG_LEFT_BUTTON;
        }
        if self.contains(PointerButton::Middle) {
            flags |= FLAG_MIDDLE_BUTTON;
        }
        if self.contains(PointerButton::Right) {
            flags |= FLAG_RIGHT_BUTTON;
        }
        flags
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorKind {
    #[default]
    Default,
    Pointer,
    Text,
    VerticalText,
    Crosshair,
    Grab,
    Grabbing,
    ResizeW,
    ResizeE,
    ResizeEW,
    ResizeN,
    ResizeS,
    ResizeNS,
    ResizeNWSE,
    ResizeNESW,
    ResizeCol,
    ResizeRow,
    NotAllowed,
    Alias,
    Copy,
    ContextMenu,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrollUnits {
    #[default]
    PrecisePixel,
    Pixel,
    Page,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum GesturePhase {
    #[default]
    None,
    Began,
    Changed,
    Ended,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WheelInput {
    pub dx: f32,
    pub dy: f32,
    pub ticks_x: f32,
    pub ticks_y: f32,
    pub units: ScrollUnits,
    pub phase: GesturePhase,
    pub momentum: GesturePhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum GestureKind {
    PinchBegin,
    PinchUpdate {
        scale: f32,
    },
    PinchEnd,
    ScrollBegin {
        dx: f32,
        dy: f32,
        units: ScrollUnits,
    },
    ScrollUpdate {
        dx: f32,
        dy: f32,
        units: ScrollUnits,
    },
    ScrollEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum PointerAction {
    Move,
    Leave,
    Button {
        button: PointerButton,
        down: bool,
        count: i32,
    },
    Wheel(WheelInput),
    Gesture {
        kind: GestureKind,
    },
}

/// Top-down hit-test layers matching docs/phase-2.md §2.5.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerHit {
    Overlay,
    Chrome,
    Popup,
    Page,
}

/// Snapshot of the current layer and measured geometry passed into [`PointerRouter`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoutingContext {
    pub overlay_open: bool,
    pub geometry: PageGeometry,
    pub popup: Option<PopupPlacement>,
}

/// Tracks CEF popup visibility, bounds and generation IDs so hiding or
/// navigation immediately invalidates queued popup paints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PopupTracker {
    active_id: Option<u64>,
    retired_through: u64,
    cef_rect: Option<LogicalRect>,
}

impl PopupTracker {
    pub fn active_id(&self) -> Option<u64> {
        self.active_id
    }

    pub fn cef_rect(&self) -> Option<LogicalRect> {
        self.active_id.and(self.cef_rect)
    }

    pub fn is_visible(&self) -> bool {
        self.active_id.is_some()
    }

    /// Apply `Update::PopupShow`. Returns `true` when any retained popup image
    /// must be dropped immediately.
    pub fn on_show(&mut self, popup_id: u64, visible: bool) -> bool {
        if visible {
            if popup_id <= self.retired_through || self.active_id.is_some_and(|id| id > popup_id) {
                return false;
            }
            let changed = self.active_id != Some(popup_id);
            self.active_id = Some(popup_id);
            if changed {
                self.cef_rect = None;
            }
            changed
        } else {
            self.retired_through = self.retired_through.max(popup_id);
            if self.active_id.is_some_and(|id| id <= self.retired_through) {
                self.active_id = None;
                self.cef_rect = None;
                return true;
            }
            false
        }
    }

    /// Apply `Update::PopupRect`. Rejects rects for hidden or retired popups.
    pub fn on_rect(&mut self, popup_id: u64, rect: LogicalRect) -> bool {
        if self.active_id != Some(popup_id) || popup_id <= self.retired_through || rect.is_empty() {
            return false;
        }
        self.cef_rect = Some(rect);
        true
    }

    /// Returns `true` if a popup paint matches the active popup generation.
    pub fn accepts_paint(&self, popup_id: u64, rect: LogicalRect) -> bool {
        self.active_id == Some(popup_id) && self.cef_rect == Some(rect)
    }

    /// Immediately clear popup state (navigation, error, disconnect, close).
    pub fn clear(&mut self) {
        if let Some(id) = self.active_id.take() {
            self.retired_through = self.retired_through.max(id);
        }
        self.cef_rect = None;
    }

    pub fn placement(&self, geometry: &PageGeometry) -> Option<PopupPlacement> {
        geometry.place_popup(self.cef_rect()?)
    }
}

/// Output emitted by [`PointerRouter`] to the engine session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PointerEventOut {
    Input {
        x: f32,
        y: f32,
        modifiers: u32,
        action: PointerAction,
    },
    CancelCapture,
}

/// Pure pointer router enforcing top-down layering, popup shift mapping,
/// overlay no-click-through dismissal, and captured drag/selection semantics.
#[derive(Clone, Debug, Default)]
pub struct PointerRouter {
    held: HeldButtons,
    suppressed: HeldButtons,
    captured: bool,
    captured_on_popup: bool,
    hovered: bool,
    wheel_phase_active: bool,
}

impl PointerRouter {
    pub fn is_captured(&self) -> bool {
        self.captured
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    pub fn held_buttons(&self) -> HeldButtons {
        self.held
    }

    pub fn hit_test(window_x: f32, window_y: f32, ctx: RoutingContext) -> LayerHit {
        if ctx.overlay_open {
            return LayerHit::Overlay;
        }
        if !ctx.geometry.contains_window_point(window_x, window_y) {
            return LayerHit::Chrome;
        }
        let (px, py) = ctx.geometry.to_page(window_x, window_y);
        if ctx.popup.is_some_and(|p| p.contains_page_point(px, py)) {
            LayerHit::Popup
        } else {
            LayerHit::Page
        }
    }

    /// Call when a browser overlay (palette or dialog) opens. Cancels any
    /// captured drag and notifies CEF that the pointer left the page.
    pub fn on_overlay_opened(&mut self) -> Vec<PointerEventOut> {
        let mut out = Vec::new();
        if let Some(cancel) = self.cancel_capture() {
            out.push(cancel);
        }
        if self.hovered {
            self.hovered = false;
            out.push(PointerEventOut::Input {
                x: 0.0,
                y: 0.0,
                modifiers: 0,
                action: PointerAction::Leave,
            });
        }
        out
    }

    /// Record that a mouse press dismissed a browser overlay so the matching
    /// release (and any moves while still held) never reaches the page.
    pub fn suppress_until_release(&mut self, button: PointerButton) {
        self.suppressed.insert(button);
    }

    pub fn on_mouse_down(
        &mut self,
        window_x: f32,
        window_y: f32,
        button: PointerButton,
        count: i32,
        key_modifiers: u32,
        ctx: RoutingContext,
    ) -> (LayerHit, Option<PointerEventOut>) {
        let hit = Self::hit_test(window_x, window_y, ctx);
        if matches!(hit, LayerHit::Overlay | LayerHit::Chrome) {
            return (hit, None);
        }
        let (px, py) = ctx.geometry.to_page(window_x, window_y);
        let (x, y) = match (hit, ctx.popup) {
            (LayerHit::Popup, Some(p)) => p.page_to_cef(px, py),
            _ => (px, py),
        };
        self.suppressed.remove(button);
        self.held.insert(button);
        self.captured = true;
        self.captured_on_popup = hit == LayerHit::Popup;
        self.hovered = true;
        (
            hit,
            Some(PointerEventOut::Input {
                x,
                y,
                modifiers: key_modifiers | self.held.cef_flags(),
                action: PointerAction::Button {
                    button,
                    down: true,
                    count: count.max(1),
                },
            }),
        )
    }

    pub fn on_mouse_move(
        &mut self,
        window_x: f32,
        window_y: f32,
        pressed_button: Option<PointerButton>,
        key_modifiers: u32,
        ctx: RoutingContext,
    ) -> Vec<PointerEventOut> {
        if ctx.overlay_open {
            return Vec::new();
        }
        if !self.suppressed.is_empty() {
            if pressed_button.is_none() {
                self.suppressed.clear();
            } else {
                return Vec::new();
            }
        }
        if self.captured {
            if pressed_button.is_none() && !self.held.is_empty() {
                return self.cancel_capture().into_iter().collect();
            }
            let (px, py) = ctx.geometry.to_page(window_x, window_y);
            let (x, y) = match (self.captured_on_popup, ctx.popup) {
                (true, Some(p)) => p.page_to_cef(px, py),
                _ => (px, py),
            };
            return vec![PointerEventOut::Input {
                x,
                y,
                modifiers: key_modifiers | self.held.cef_flags(),
                action: PointerAction::Move,
            }];
        }
        if ctx.geometry.contains_window_point(window_x, window_y) {
            let (px, py) = ctx.geometry.to_page(window_x, window_y);
            let (x, y) = match ctx.popup {
                Some(p) if p.contains_page_point(px, py) => p.page_to_cef(px, py),
                _ => (px, py),
            };
            self.hovered = true;
            vec![PointerEventOut::Input {
                x,
                y,
                modifiers: key_modifiers | self.held.cef_flags(),
                action: PointerAction::Move,
            }]
        } else if self.hovered {
            self.hovered = false;
            let (px, py) = ctx.geometry.to_page(window_x, window_y);
            vec![PointerEventOut::Input {
                x: px,
                y: py,
                modifiers: key_modifiers,
                action: PointerAction::Leave,
            }]
        } else {
            Vec::new()
        }
    }

    pub fn on_mouse_up(
        &mut self,
        window_x: f32,
        window_y: f32,
        button: PointerButton,
        count: i32,
        key_modifiers: u32,
        ctx: RoutingContext,
    ) -> Option<PointerEventOut> {
        if self.suppressed.contains(button) {
            self.suppressed.remove(button);
            return None;
        }
        if ctx.overlay_open {
            return None;
        }
        if !self.captured && !self.held.contains(button) {
            return None;
        }
        self.held.remove(button);
        let (px, py) = ctx.geometry.to_page(window_x, window_y);
        let (x, y) = match (self.captured_on_popup, ctx.popup) {
            (true, Some(p)) => p.page_to_cef(px, py),
            _ => (px, py),
        };
        if self.held.is_empty() {
            self.captured = false;
            self.captured_on_popup = false;
        }
        self.hovered = ctx.geometry.contains_window_point(window_x, window_y);
        Some(PointerEventOut::Input {
            x,
            y,
            modifiers: key_modifiers | self.held.cef_flags(),
            action: PointerAction::Button {
                button,
                down: false,
                count: count.max(1),
            },
        })
    }

    pub fn on_mouse_exit(
        &mut self,
        window_x: f32,
        window_y: f32,
        key_modifiers: u32,
        geometry: &PageGeometry,
    ) -> Vec<PointerEventOut> {
        self.suppressed.clear();
        let mut out = Vec::new();
        if let Some(cancel) = self.cancel_capture() {
            out.push(cancel);
        }
        if self.hovered {
            self.hovered = false;
            let (px, py) = geometry.to_page(window_x, window_y);
            out.push(PointerEventOut::Input {
                x: px,
                y: py,
                modifiers: key_modifiers,
                action: PointerAction::Leave,
            });
        }
        out
    }

    pub fn on_wheel(
        &mut self,
        window_x: f32,
        window_y: f32,
        mut wheel: WheelInput,
        key_modifiers: u32,
        ctx: RoutingContext,
    ) -> Option<PointerEventOut> {
        if ctx.overlay_open || !ctx.geometry.contains_window_point(window_x, window_y) {
            self.wheel_phase_active = false;
            return None;
        }
        // CEF requires coherent Began -> Changed -> Ended/Cancelled sequences.
        // Platforms without explicit wheel begin/end (such as GPUI Wayland)
        // emit Changed alone; normalize those to GesturePhase::None so Chromium
        // never drops high-precision deltas.
        wheel.phase = match wheel.phase {
            GesturePhase::Began => {
                self.wheel_phase_active = true;
                GesturePhase::Began
            }
            GesturePhase::Changed => {
                if self.wheel_phase_active {
                    GesturePhase::Changed
                } else {
                    GesturePhase::None
                }
            }
            GesturePhase::Ended | GesturePhase::Cancelled => {
                if self.wheel_phase_active {
                    self.wheel_phase_active = false;
                    wheel.phase
                } else {
                    GesturePhase::None
                }
            }
            GesturePhase::None => {
                self.wheel_phase_active = false;
                GesturePhase::None
            }
        };
        let (px, py) = ctx.geometry.to_page(window_x, window_y);
        let (x, y) = match ctx.popup {
            Some(p) if p.contains_page_point(px, py) => p.page_to_cef(px, py),
            _ => (px, py),
        };
        Some(PointerEventOut::Input {
            x,
            y,
            modifiers: key_modifiers | self.held.cef_flags(),
            action: PointerAction::Wheel(wheel),
        })
    }

    pub fn on_gesture(
        &mut self,
        window_x: f32,
        window_y: f32,
        kind: GestureKind,
        key_modifiers: u32,
        ctx: RoutingContext,
    ) -> Option<PointerEventOut> {
        if ctx.overlay_open || !ctx.geometry.contains_window_point(window_x, window_y) {
            return None;
        }
        let (px, py) = ctx.geometry.to_page(window_x, window_y);
        let (x, y) = match ctx.popup {
            Some(p) if p.contains_page_point(px, py) => p.page_to_cef(px, py),
            _ => (px, py),
        };
        Some(PointerEventOut::Input {
            x,
            y,
            modifiers: key_modifiers | self.held.cef_flags(),
            action: PointerAction::Gesture { kind },
        })
    }

    pub fn cancel_capture(&mut self) -> Option<PointerEventOut> {
        if self.captured || !self.held.is_empty() {
            self.captured = false;
            self.captured_on_popup = false;
            self.held.clear();
            Some(PointerEventOut::CancelCapture)
        } else {
            None
        }
    }

    pub fn reset_document(&mut self) {
        self.captured = false;
        self.captured_on_popup = false;
        self.held.clear();
        self.hovered = false;
        self.wheel_phase_active = false;
    }
}

/// Touchpad finger-lift detection window (Wayland `gpui_platform_linux` does
/// not forward `wl_pointer::Event::AxisStop`, so ~3 missed 125 Hz trackpad
/// intervals cleanly detect lift without false-triggering mid-scroll).
pub const FINGER_LIFT_TIMEOUT: Duration = Duration::from_millis(26);
const VELOCITY_WINDOW: Duration = Duration::from_millis(75);
const MAX_SAMPLE_GAP: Duration = Duration::from_millis(55);
const BOOST_WINDOW: Duration = Duration::from_millis(450);
const BOOST_FACTOR: f32 = 0.85;
const MIN_FLING_SPEED: f32 = 110.0;
const MAX_FLING_SPEED: f32 = 45_000.0;
const STOP_SPEED: f32 = 14.0;
const FRICTION_TAU_BASE: f32 = 0.34;
const FRICTION_TAU_FAST: f32 = 0.56;
const HIGH_SPEED_GAIN_START: f32 = 2400.0;
const HIGH_SPEED_GAIN_SPAN: f32 = 4500.0;
const HIGH_SPEED_GAIN_MAX: f32 = 0.90;
const AXIS_LOCK_RATIO: f32 = 0.14;

#[derive(Clone, Copy, Debug)]
struct ScrollSample {
    at: Instant,
    dx: f32,
    dy: f32,
}

/// Output wheel event emitted by [`KineticScroller`] with window coordinates
/// and modifier flags ready to route through [`PointerRouter::on_wheel`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct KineticWheelEvent {
    pub window_x: f32,
    pub window_y: f32,
    pub modifiers: u32,
    pub wheel: WheelInput,
}

/// Scheduling hint returned by [`KineticScroller`] for the display-paced timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KineticNext {
    /// Neither finger tracking nor momentum coasting is active.
    Idle,
    /// Sleep for at most this duration before calling [`KineticScroller::tick`].
    Wait(Duration),
}

/// Synthesizes coherent finger scroll phases (`Began -> Changed -> Ended`) and
/// display-refresh-paced kinetic scroll inertia (`momentum: Began -> Changed -> Ended`)
/// for continuous pixel touchpad input on platforms (such as Wayland) whose
/// compositor does not generate momentum events.
#[derive(Debug, Default)]
pub struct KineticScroller {
    samples: VecDeque<ScrollSample>,
    finger_active: bool,
    last_finger_at: Option<Instant>,
    momentum_active: bool,
    momentum_started: bool,
    last_tick_at: Option<Instant>,
    vx: f32,
    vy: f32,
    carryover: Option<(Instant, f32, f32)>,
    last_pos: (f32, f32),
    last_modifiers: u32,
}

impl KineticScroller {
    pub fn is_active(&self) -> bool {
        self.finger_active || self.momentum_active
    }

    pub fn is_coasting(&self) -> bool {
        self.momentum_active
    }

    /// Processes a continuous pixel touchpad scroll event (`ScrollDelta::Pixels`).
    #[allow(clippy::too_many_arguments)]
    pub fn on_pixel_scroll(
        &mut self,
        now: Instant,
        window_x: f32,
        window_y: f32,
        dx: f32,
        dy: f32,
        incoming_phase: GesturePhase,
        modifiers: u32,
    ) -> (Vec<KineticWheelEvent>, KineticNext) {
        let dx = if dx.is_finite() { dx } else { 0.0 };
        let dy = if dy.is_finite() { dy } else { 0.0 };
        let zoom_modifier = modifiers & (FLAG_CONTROL | FLAG_COMMAND) != 0;
        let mut events = Vec::new();

        // Touching the touchpad during momentum coasting immediately hands
        // control back to the user and cancels Blink's previous momentum latch.
        if self.momentum_active {
            if self.momentum_started {
                events.push(self.make_event(
                    self.last_pos.0,
                    self.last_pos.1,
                    self.last_modifiers,
                    0.0,
                    0.0,
                    GesturePhase::None,
                    GesturePhase::Cancelled,
                ));
            }
            if !zoom_modifier {
                self.carryover = Some((now, self.vx, self.vy));
            } else {
                self.carryover = None;
            }
            self.momentum_active = false;
            self.momentum_started = false;
            self.last_tick_at = None;
            self.vx = 0.0;
            self.vy = 0.0;
        }

        // Ctrl/Cmd + wheel zooms rather than scrolling — never coast a zoom.
        if zoom_modifier {
            if self.finger_active {
                self.finger_active = false;
                self.last_finger_at = None;
                events.push(self.make_event(
                    self.last_pos.0,
                    self.last_pos.1,
                    self.last_modifiers,
                    0.0,
                    0.0,
                    GesturePhase::Ended,
                    GesturePhase::None,
                ));
            }
            self.samples.clear();
            self.carryover = None;
            if dx != 0.0 || dy != 0.0 {
                events.push(self.make_event(
                    window_x,
                    window_y,
                    modifiers,
                    dx,
                    dy,
                    GesturePhase::None,
                    GesturePhase::None,
                ));
            }
            return (events, KineticNext::Idle);
        }

        if dx == 0.0
            && dy == 0.0
            && !matches!(
                incoming_phase,
                GesturePhase::Ended | GesturePhase::Cancelled
            )
        {
            return (
                events,
                if self.finger_active {
                    KineticNext::Wait(FINGER_LIFT_TIMEOUT)
                } else {
                    KineticNext::Idle
                },
            );
        }

        self.last_pos = (window_x, window_y);
        self.last_modifiers = modifiers;
        self.last_finger_at = Some(now);

        match incoming_phase {
            GesturePhase::Ended | GesturePhase::Cancelled => {
                if dx != 0.0 || dy != 0.0 {
                    self.push_sample(now, dx, dy);
                    let phase = if !self.finger_active {
                        self.finger_active = true;
                        GesturePhase::Began
                    } else {
                        GesturePhase::Changed
                    };
                    events.push(self.make_event(
                        window_x,
                        window_y,
                        modifiers,
                        dx,
                        dy,
                        phase,
                        GesturePhase::None,
                    ));
                }
                if self.finger_active {
                    self.finger_active = false;
                    self.last_finger_at = None;
                    events.push(self.make_event(
                        window_x,
                        window_y,
                        modifiers,
                        0.0,
                        0.0,
                        incoming_phase,
                        GesturePhase::None,
                    ));
                }
                if incoming_phase == GesturePhase::Ended {
                    self.try_launch_momentum(now);
                    if self.momentum_active {
                        self.last_tick_at = Some(now);
                        return (events, KineticNext::Wait(Duration::ZERO));
                    }
                } else {
                    self.samples.clear();
                    self.carryover = None;
                }
                (events, KineticNext::Idle)
            }
            GesturePhase::Began | GesturePhase::Changed | GesturePhase::None => {
                self.push_sample(now, dx, dy);
                let phase = if !self.finger_active {
                    self.finger_active = true;
                    GesturePhase::Began
                } else {
                    GesturePhase::Changed
                };
                events.push(self.make_event(
                    window_x,
                    window_y,
                    modifiers,
                    dx,
                    dy,
                    phase,
                    GesturePhase::None,
                ));
                (events, KineticNext::Wait(FINGER_LIFT_TIMEOUT))
            }
        }
    }

    /// Advances finger-lift detection or one display-paced momentum frame.
    pub fn tick(
        &mut self,
        now: Instant,
        frame_interval: Duration,
    ) -> (Vec<KineticWheelEvent>, KineticNext) {
        let mut events = Vec::new();
        let frame_interval =
            frame_interval.clamp(Duration::from_millis(4), Duration::from_millis(33));

        if self.finger_active {
            if let Some(last) = self.last_finger_at {
                let elapsed = now.saturating_duration_since(last);
                if elapsed < FINGER_LIFT_TIMEOUT {
                    return (events, KineticNext::Wait(FINGER_LIFT_TIMEOUT - elapsed));
                }
            }
            self.finger_active = false;
            self.last_finger_at = None;
            events.push(self.make_event(
                self.last_pos.0,
                self.last_pos.1,
                self.last_modifiers,
                0.0,
                0.0,
                GesturePhase::Ended,
                GesturePhase::None,
            ));
            self.try_launch_momentum(now);
            if !self.momentum_active {
                return (events, KineticNext::Idle);
            }
            self.last_tick_at = Some(now);
            let initial_dt = frame_interval.as_secs_f32().clamp(0.004, 0.016);
            self.step_momentum(initial_dt, &mut events);
            let next = if self.momentum_active {
                KineticNext::Wait(frame_interval)
            } else {
                KineticNext::Idle
            };
            return (events, next);
        }

        if self.momentum_active {
            let dt = self
                .last_tick_at
                .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
                .unwrap_or_else(|| frame_interval.as_secs_f32())
                .clamp(0.001, 0.033);
            self.last_tick_at = Some(now);
            self.step_momentum(dt, &mut events);
            let next = if self.momentum_active {
                KineticNext::Wait(frame_interval)
            } else {
                KineticNext::Idle
            };
            return (events, next);
        }

        (events, KineticNext::Idle)
    }

    /// Immediately cancels any active finger gesture or kinetic coast and
    /// returns the closing `Cancelled` wheel event(s) for Blink.
    pub fn cancel(&mut self) -> Vec<KineticWheelEvent> {
        let mut events = Vec::new();
        self.samples.clear();
        self.carryover = None;
        self.last_finger_at = None;
        self.last_tick_at = None;
        if self.finger_active {
            self.finger_active = false;
            events.push(self.make_event(
                self.last_pos.0,
                self.last_pos.1,
                self.last_modifiers,
                0.0,
                0.0,
                GesturePhase::Cancelled,
                GesturePhase::None,
            ));
        }
        if self.momentum_active {
            let was_started = self.momentum_started;
            self.momentum_active = false;
            self.momentum_started = false;
            self.vx = 0.0;
            self.vy = 0.0;
            if was_started {
                events.push(self.make_event(
                    self.last_pos.0,
                    self.last_pos.1,
                    self.last_modifiers,
                    0.0,
                    0.0,
                    GesturePhase::None,
                    GesturePhase::Cancelled,
                ));
            }
        }
        events
    }

    /// Silently clears all state (e.g. after document commit or close).
    pub fn reset(&mut self) {
        self.samples.clear();
        self.finger_active = false;
        self.last_finger_at = None;
        self.momentum_active = false;
        self.momentum_started = false;
        self.last_tick_at = None;
        self.vx = 0.0;
        self.vy = 0.0;
        self.carryover = None;
    }

    fn push_sample(&mut self, now: Instant, dx: f32, dy: f32) {
        if let Some(last) = self.samples.back()
            && now.saturating_duration_since(last.at) > MAX_SAMPLE_GAP
        {
            self.samples.clear();
        }
        self.samples.push_back(ScrollSample { at: now, dx, dy });
        while let Some(front) = self.samples.front() {
            if now.saturating_duration_since(front.at) > VELOCITY_WINDOW && self.samples.len() > 2 {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn try_launch_momentum(&mut self, now: Instant) {
        let (vx, vy) = self.estimate_velocity(now);
        self.samples.clear();
        if vx == 0.0 && vy == 0.0 {
            self.momentum_active = false;
            self.momentum_started = false;
            self.vx = 0.0;
            self.vy = 0.0;
            return;
        }
        self.vx = vx;
        self.vy = vy;
        self.momentum_active = true;
        self.momentum_started = false;
    }

    fn estimate_velocity(&mut self, now: Instant) -> (f32, f32) {
        let Some(newest) = self.samples.back().copied() else {
            return (0.0, 0.0);
        };
        if now.saturating_duration_since(newest.at) > Duration::from_millis(60) {
            self.carryover = None;
            return (0.0, 0.0);
        }

        let n = self.samples.len();
        let (mut vx, mut vy) = if n == 1 {
            if newest.dx.hypot(newest.dy) < 16.0 {
                return (0.0, 0.0);
            }
            (newest.dx / 0.016, newest.dy / 0.016)
        } else {
            let oldest = self.samples[0];
            let span = newest.at.saturating_duration_since(oldest.at).as_secs_f32();
            let avg_step = (span / (n - 1) as f32).clamp(0.004, 0.025);
            let total_dt = (span + avg_step).max(0.016);
            let (sum_x, sum_y) = self
                .samples
                .iter()
                .fold((0.0f32, 0.0f32), |(ax, ay), s| (ax + s.dx, ay + s.dy));
            let avg_vx = sum_x / total_dt;
            let avg_vy = sum_y / total_dt;

            if n >= 4 {
                let s1 = self.samples[n - 2];
                let s2 = self.samples[n - 1];
                let tail_dt =
                    (s2.at.saturating_duration_since(s1.at).as_secs_f32() + avg_step).max(0.012);
                let tail_vx = (s1.dx + s2.dx) / tail_dt;
                let tail_vy = (s1.dy + s2.dy) / tail_dt;
                let avg_speed = avg_vx.hypot(avg_vy);
                let tail_speed = tail_vx.hypot(tail_vy);
                let s1_speed = s1.dx.hypot(s1.dy) / avg_step;
                let s2_speed = s2.dx.hypot(s2.dy) / avg_step;
                // Compute peak recent 2-sample velocity so fast accelerating
                // flicks (or a single soft glass-liftoff sample) keep full speed.
                let mut peak_vx = avg_vx;
                let mut peak_vy = avg_vy;
                let mut peak_speed = avg_speed;
                for w in 0..(n - 1) {
                    let a = self.samples[w];
                    let b = self.samples[w + 1];
                    let w_dt =
                        (b.at.saturating_duration_since(a.at).as_secs_f32() + avg_step).max(0.012);
                    let w_vx = (a.dx + b.dx) / w_dt;
                    let w_vy = (a.dy + b.dy) / w_dt;
                    let w_speed = w_vx.hypot(w_vy);
                    if w_speed > peak_speed {
                        peak_speed = w_speed;
                        peak_vx = w_vx;
                        peak_vy = w_vy;
                    }
                }
                // Genuine deliberate braking (both trailing samples slow) stops
                // cleanly; a single trailing liftoff dip preserves peak fling speed.
                if tail_speed < avg_speed * 0.45 && s1_speed < avg_speed * 0.65 {
                    (tail_vx, tail_vy)
                } else if s2_speed < s1_speed * 0.35 && peak_speed > avg_speed {
                    (
                        0.35 * avg_vx + 0.65 * peak_vx,
                        0.35 * avg_vy + 0.65 * peak_vy,
                    )
                } else if tail_speed > avg_speed {
                    (
                        0.25 * avg_vx + 0.75 * tail_vx,
                        0.25 * avg_vy + 0.75 * tail_vy,
                    )
                } else {
                    (0.5 * avg_vx + 0.5 * tail_vx, 0.5 * avg_vy + 0.5 * tail_vy)
                }
            } else {
                (avg_vx, avg_vy)
            }
        };

        // Smooth non-linear fling boost for fast touchpad flicks (matching
        // macOS / libinput long-document scrolling while keeping slow scrolls 1:1).
        let base_speed = vx.hypot(vy);
        if base_speed > HIGH_SPEED_GAIN_START {
            let t = ((base_speed - HIGH_SPEED_GAIN_START) / HIGH_SPEED_GAIN_SPAN).clamp(0.0, 2.0);
            let gain = 1.0 + (HIGH_SPEED_GAIN_MAX * 0.5 * t);
            vx *= gain;
            vy *= gain;
        }

        // Consecutive rapid flicks in the same direction carry over momentum
        // so double/triple flicks rocket cleanly down long pages.
        if let Some((at, prev_vx, prev_vy)) = self.carryover.take()
            && now.saturating_duration_since(at) <= BOOST_WINDOW
            && vx * prev_vx + vy * prev_vy > 0.0
        {
            if vx * prev_vx > 0.0 {
                vx += prev_vx * BOOST_FACTOR;
            }
            if vy * prev_vy > 0.0 {
                vy += prev_vy * BOOST_FACTOR;
            }
        }

        // Prevent subtle diagonal drift on predominantly vertical or horizontal flicks.
        if vx.abs() < vy.abs() * AXIS_LOCK_RATIO {
            vx = 0.0;
        } else if vy.abs() < vx.abs() * AXIS_LOCK_RATIO {
            vy = 0.0;
        }

        let speed = vx.hypot(vy);
        if !speed.is_finite() || speed < MIN_FLING_SPEED {
            return (0.0, 0.0);
        }
        if speed > MAX_FLING_SPEED {
            let scale = MAX_FLING_SPEED / speed;
            vx *= scale;
            vy *= scale;
        }
        (vx, vy)
    }

    fn step_momentum(&mut self, dt: f32, events: &mut Vec<KineticWheelEvent>) {
        let speed = self.vx.hypot(self.vy);
        let fast_blend = ((speed - HIGH_SPEED_GAIN_START) / 7000.0).clamp(0.0, 1.0);
        let tau = FRICTION_TAU_BASE + (FRICTION_TAU_FAST - FRICTION_TAU_BASE) * fast_blend;
        let decay = (-dt / tau).exp();
        let displacement_scale = tau * (1.0 - decay);
        let dx = self.vx * displacement_scale;
        let dy = self.vy * displacement_scale;
        self.vx *= decay;
        self.vy *= decay;

        let momentum = if !self.momentum_started {
            self.momentum_started = true;
            GesturePhase::Began
        } else {
            GesturePhase::Changed
        };
        events.push(self.make_event(
            self.last_pos.0,
            self.last_pos.1,
            self.last_modifiers,
            dx,
            dy,
            GesturePhase::None,
            momentum,
        ));

        if self.vx.hypot(self.vy) < STOP_SPEED {
            self.momentum_active = false;
            self.momentum_started = false;
            self.last_tick_at = None;
            self.vx = 0.0;
            self.vy = 0.0;
            events.push(self.make_event(
                self.last_pos.0,
                self.last_pos.1,
                self.last_modifiers,
                0.0,
                0.0,
                GesturePhase::None,
                GesturePhase::Ended,
            ));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_event(
        &self,
        window_x: f32,
        window_y: f32,
        modifiers: u32,
        dx: f32,
        dy: f32,
        phase: GesturePhase,
        momentum: GesturePhase,
    ) -> KineticWheelEvent {
        KineticWheelEvent {
            window_x,
            window_y,
            modifiers,
            wheel: WheelInput {
                dx,
                dy,
                ticks_x: dx / 120.0,
                ticks_y: dy / 120.0,
                units: ScrollUnits::PrecisePixel,
                phase,
                momentum,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::PageBounds;

    fn sample_ctx(overlay_open: bool, popup: Option<PopupPlacement>) -> RoutingContext {
        RoutingContext {
            overlay_open,
            geometry: PageGeometry::new(1, PageBounds::new(200.0, 42.0, 760.0, 598.0), 1.0),
            popup,
        }
    }

    #[test]
    fn overlay_dismissal_never_clicks_through_to_page() {
        let mut router = PointerRouter::default();

        let (hit, out) = router.on_mouse_down(
            300.0,
            200.0,
            PointerButton::Left,
            1,
            0,
            sample_ctx(true, None),
        );
        assert_eq!(hit, LayerHit::Overlay);
        assert_eq!(out, None);

        // Overlay closes on press -> suppress until release.
        router.suppress_until_release(PointerButton::Left);

        // Intervening move while button still held is swallowed.
        assert!(
            router
                .on_mouse_move(
                    305.0,
                    205.0,
                    Some(PointerButton::Left),
                    0,
                    sample_ctx(false, None),
                )
                .is_empty()
        );

        // Matching release over the page is swallowed (zero page events).
        assert_eq!(
            router.on_mouse_up(
                305.0,
                205.0,
                PointerButton::Left,
                1,
                0,
                sample_ctx(false, None)
            ),
            None
        );

        // Subsequent click on the page works normally.
        let (hit, out) = router.on_mouse_down(
            305.0,
            205.0,
            PointerButton::Left,
            1,
            0,
            sample_ctx(false, None),
        );
        assert_eq!(hit, LayerHit::Page);
        assert!(matches!(
            out,
            Some(PointerEventOut::Input {
                x,
                y,
                modifiers: FLAG_LEFT_BUTTON,
                action: PointerAction::Button {
                    button: PointerButton::Left,
                    down: true,
                    count: 1
                }
            }) if x == 105.0 && y == 163.0
        ));
    }

    #[test]
    fn captured_drag_crosses_rail_and_finishes_on_release_outside_page() {
        let ctx = sample_ctx(false, None);
        let mut router = PointerRouter::default();

        let (hit, down) = router.on_mouse_down(240.0, 142.0, PointerButton::Left, 1, 0, ctx);
        assert_eq!(hit, LayerHit::Page);
        assert!(down.is_some());
        assert!(router.is_captured());

        // Drag crosses into the left rail (x = 80 < 200 -> page x = -120).
        let moves = router.on_mouse_move(80.0, 152.0, Some(PointerButton::Left), 0, ctx);
        assert_eq!(
            moves,
            vec![PointerEventOut::Input {
                x: -120.0,
                y: 110.0,
                modifiers: FLAG_LEFT_BUTTON,
                action: PointerAction::Move,
            }]
        );

        // Release over the rail delivers MouseUp with post-transition flags = 0 and ends capture.
        let up = router.on_mouse_up(80.0, 152.0, PointerButton::Left, 1, 0, ctx);
        assert_eq!(
            up,
            Some(PointerEventOut::Input {
                x: -120.0,
                y: 110.0,
                modifiers: 0,
                action: PointerAction::Button {
                    button: PointerButton::Left,
                    down: false,
                    count: 1,
                },
            })
        );
        assert!(!router.is_captured());
    }

    #[test]
    fn drag_cancels_when_overlay_opens_or_pointer_exits_window() {
        let ctx = sample_ctx(false, None);
        let mut router = PointerRouter::default();

        router.on_mouse_down(250.0, 100.0, PointerButton::Left, 1, 0, ctx);
        assert!(router.is_captured());
        let events = router.on_overlay_opened();
        assert_eq!(events[0], PointerEventOut::CancelCapture);
        assert!(matches!(
            events[1],
            PointerEventOut::Input {
                action: PointerAction::Leave,
                ..
            }
        ));
        assert!(!router.is_captured());

        // Start another drag and exit the window.
        router.on_mouse_down(250.0, 100.0, PointerButton::Right, 1, 0, ctx);
        assert!(router.is_captured());
        let exit_events = router.on_mouse_exit(0.0, 0.0, 0, &ctx.geometry);
        assert_eq!(exit_events[0], PointerEventOut::CancelCapture);
        assert!(!router.is_captured());
    }

    #[test]
    fn shifted_popup_hit_test_and_coordinate_inversion() {
        let geom = PageGeometry::new(1, PageBounds::new(100.0, 40.0, 400.0, 300.0), 1.0);
        let mut tracker = PopupTracker::default();
        assert!(tracker.on_show(1, true));
        assert!(tracker.on_rect(1, LogicalRect::new(320, 250, 120, 100)));
        let placed = tracker.placement(&geom).unwrap();
        assert_eq!((placed.shift_x, placed.shift_y), (-40, -50));

        let ctx = RoutingContext {
            overlay_open: false,
            geometry: geom,
            popup: Some(placed),
        };
        let mut router = PointerRouter::default();
        // Window point (390, 250) -> page point (290, 210) -> inside shifted popup -> CEF (330, 260).
        let (hit, out) = router.on_mouse_down(390.0, 250.0, PointerButton::Left, 1, 0, ctx);
        assert_eq!(hit, LayerHit::Popup);
        assert_eq!(
            out,
            Some(PointerEventOut::Input {
                x: 330.0,
                y: 260.0,
                modifiers: FLAG_LEFT_BUTTON,
                action: PointerAction::Button {
                    button: PointerButton::Left,
                    down: true,
                    count: 1,
                },
            })
        );
    }

    #[test]
    fn orphan_wheel_changed_phase_normalizes_to_none_while_coherent_sequences_preserve_phase() {
        let ctx = sample_ctx(false, None);
        let mut router = PointerRouter::default();

        let make = |phase| WheelInput {
            dx: 0.0,
            dy: -18.5,
            ticks_x: 0.0,
            ticks_y: -18.5 / 120.0,
            units: ScrollUnits::PrecisePixel,
            phase,
            momentum: GesturePhase::None,
        };

        // Wayland-style standalone Changed without Began normalizes to None.
        let out = router
            .on_wheel(300.0, 200.0, make(GesturePhase::Changed), 0, ctx)
            .unwrap();
        assert!(matches!(
            out,
            PointerEventOut::Input {
                action: PointerAction::Wheel(WheelInput {
                    phase: GesturePhase::None,
                    ..
                }),
                ..
            }
        ));

        // Coherent Began -> Changed -> Ended preserves all phases.
        for expected in [
            GesturePhase::Began,
            GesturePhase::Changed,
            GesturePhase::Ended,
        ] {
            let out = router
                .on_wheel(300.0, 200.0, make(expected), 0, ctx)
                .unwrap();
            assert!(matches!(
                out,
                PointerEventOut::Input {
                    action: PointerAction::Wheel(WheelInput { phase, .. }),
                    ..
                } if phase == expected
            ));
        }
    }

    #[test]
    fn retired_messages_cannot_move_or_hide_a_newer_popup() {
        let mut tracker = PopupTracker::default();
        let old = LogicalRect::new(0, 0, 100, 40);
        let current = LogicalRect::new(20, 30, 90, 40);
        assert!(tracker.on_show(4, true));
        assert!(tracker.on_rect(4, old));
        assert!(tracker.on_rect(4, current));
        assert!(!tracker.accepts_paint(4, old));
        assert!(!tracker.on_show(3, true));
        assert!(!tracker.on_show(3, false));
        assert!(tracker.accepts_paint(4, current));
    }

    #[test]
    fn hiding_popup_invalidates_queued_paints() {
        let mut tracker = PopupTracker::default();
        assert!(tracker.on_show(1, true));
        assert!(tracker.on_rect(1, LogicalRect::new(10, 20, 100, 80)));
        assert!(tracker.accepts_paint(1, LogicalRect::new(10, 20, 100, 80)));
        assert!(tracker.on_show(1, false));
        assert!(!tracker.is_visible());
        assert!(!tracker.accepts_paint(1, LogicalRect::new(10, 20, 100, 80)));
        assert!(!tracker.on_show(1, true));
        assert!(tracker.on_show(2, true));
        assert!(tracker.on_rect(2, LogicalRect::new(10, 20, 100, 80)));
        assert!(tracker.accepts_paint(2, LogicalRect::new(10, 20, 100, 80)));
    }

    #[test]
    fn kinetic_scroller_launches_smooth_120hz_coast_after_finger_flick_and_stops_cleanly() {
        let mut scroller = KineticScroller::default();
        let t0 = Instant::now();
        let frame = Duration::from_micros(8333);

        // Simulate a 5-sample 125 Hz downward flick (dy = -16 px / 8 ms => -2000 px/s).
        for i in 0..5u64 {
            let t = t0 + Duration::from_millis(i * 8);
            let (ev, next) =
                scroller.on_pixel_scroll(t, 400.0, 300.0, 0.5, -16.0, GesturePhase::Changed, 0);
            assert_eq!(ev.len(), 1);
            assert_eq!(
                ev[0].wheel.phase,
                if i == 0 {
                    GesturePhase::Began
                } else {
                    GesturePhase::Changed
                }
            );
            assert_eq!(ev[0].wheel.momentum, GesturePhase::None);
            assert_eq!(next, KineticNext::Wait(FINGER_LIFT_TIMEOUT));
        }

        // Before lift timeout expires, tick asks to wait the remaining duration.
        let (early, next) = scroller.tick(t0 + Duration::from_millis(42), frame);
        assert!(early.is_empty());
        assert!(matches!(next, KineticNext::Wait(_)));

        // Once lift timeout elapses (32 + 28 = 60 ms), finger phase closes and
        // momentum begins with zero sideways drift (axis-locked).
        let mut now = t0 + Duration::from_millis(60);
        let (launch, mut next) = scroller.tick(now, frame);
        assert_eq!(launch.len(), 2);
        assert_eq!(launch[0].wheel.phase, GesturePhase::Ended);
        assert_eq!(launch[0].wheel.momentum, GesturePhase::None);
        assert_eq!(launch[1].wheel.phase, GesturePhase::None);
        assert_eq!(launch[1].wheel.momentum, GesturePhase::Began);
        assert_eq!(launch[1].wheel.dx, 0.0);
        assert!(launch[1].wheel.dy < -8.0);
        assert!(scroller.is_coasting());

        let mut coast_total_y = launch[1].wheel.dy;
        let mut coast_frames = 1usize;
        let mut saw_ended = false;
        while let KineticNext::Wait(wait) = next {
            now += wait;
            let (ev, n) = scroller.tick(now, frame);
            next = n;
            for item in ev {
                assert_eq!(item.wheel.phase, GesturePhase::None);
                coast_total_y += item.wheel.dy;
                if item.wheel.momentum == GesturePhase::Ended {
                    saw_ended = true;
                } else {
                    coast_frames += 1;
                }
            }
            assert!(coast_frames < 500, "coast must converge cleanly");
        }
        assert!(saw_ended, "momentum must terminate with Ended");
        assert!(!scroller.is_active());
        // Total travel ~ v0 * tau = -2000 * 0.34 = -680 px.
        assert!(
            coast_total_y < -450.0 && coast_total_y > -900.0,
            "unexpected coast distance: {coast_total_y}"
        );
    }

    #[test]
    fn kinetic_scroller_honors_braking_ctrl_zoom_and_instant_cancellation() {
        let mut scroller = KineticScroller::default();
        let t0 = Instant::now();
        let frame = Duration::from_micros(8333);

        // Fast start followed by clear finger braking right before lift -> no fling.
        for (i, dy) in [-24.0f32, -20.0, -8.0, -1.0, -0.4].into_iter().enumerate() {
            let _ = scroller.on_pixel_scroll(
                t0 + Duration::from_millis(i as u64 * 8),
                300.0,
                300.0,
                0.0,
                dy,
                GesturePhase::Changed,
                0,
            );
        }
        let (ev, next) = scroller.tick(t0 + Duration::from_millis(65), frame);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].wheel.phase, GesturePhase::Ended);
        assert_eq!(next, KineticNext::Idle);
        assert!(!scroller.is_coasting());

        // Ctrl+wheel zoom never starts inertia.
        let (ev, next) = scroller.on_pixel_scroll(
            t0 + Duration::from_millis(200),
            300.0,
            300.0,
            0.0,
            -30.0,
            GesturePhase::Changed,
            FLAG_CONTROL,
        );
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].wheel.phase, GesturePhase::None);
        assert_eq!(next, KineticNext::Idle);

        // Flick, start coasting, then cancel immediately on click/key.
        for i in 0..4u64 {
            let _ = scroller.on_pixel_scroll(
                t0 + Duration::from_millis(300 + i * 8),
                300.0,
                300.0,
                0.0,
                -18.0,
                GesturePhase::Changed,
                0,
            );
        }
        let _ = scroller.tick(t0 + Duration::from_millis(360), frame);
        assert!(scroller.is_coasting());
        let cancelled = scroller.cancel();
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0].wheel.momentum, GesturePhase::Cancelled);
        assert!(!scroller.is_active());
    }

    #[test]
    fn kinetic_scroller_scales_fast_flicks_and_rapid_double_flicks_without_artificial_wall() {
        let mut scroller = KineticScroller::default();
        let t0 = Instant::now();
        let frame = Duration::from_micros(8333);

        // Fast flick: 5 samples accelerating up to -140 px / 8 ms (~17,500 px/s)
        // followed by a tiny glass-liftoff trailing sample (-12 px).
        for (i, dy) in [-40.0f32, -80.0, -120.0, -140.0, -12.0]
            .into_iter()
            .enumerate()
        {
            let _ = scroller.on_pixel_scroll(
                t0 + Duration::from_millis(i as u64 * 8),
                400.0,
                300.0,
                0.0,
                dy,
                GesturePhase::Changed,
                0,
            );
        }
        let mut now = t0 + Duration::from_millis(64);
        let (launch, mut next) = scroller.tick(now, frame);
        assert!(scroller.is_coasting());
        let mut single_fast_travel = launch[1].wheel.dy;
        let mut frames = 0usize;
        while let KineticNext::Wait(wait) = next {
            now += wait;
            let (ev, n) = scroller.tick(now, frame);
            next = n;
            for item in ev {
                single_fast_travel += item.wheel.dy;
            }
            frames += 1;
            assert!(frames < 900);
        }
        // Previously capped near ~3,230 px; fast flick must glide dramatically further.
        assert!(
            single_fast_travel < -6500.0,
            "fast flick should exceed old 9500 px/s cap: got {single_fast_travel}"
        );

        // Rapid double flick within BOOST_WINDOW compounds speed further.
        let t2 = now + Duration::from_millis(200);
        for (i, dy) in [-50.0f32, -90.0, -130.0, -140.0].into_iter().enumerate() {
            let _ = scroller.on_pixel_scroll(
                t2 + Duration::from_millis(i as u64 * 8),
                400.0,
                300.0,
                0.0,
                dy,
                GesturePhase::Changed,
                0,
            );
        }
        let mut now2 = t2 + Duration::from_millis(56);
        let (_, _) = scroller.tick(now2, frame);
        // Second flick 60 ms into coasting should carry over and boost velocity.
        let t3 = now2 + Duration::from_millis(60);
        for (i, dy) in [-50.0f32, -90.0, -130.0, -140.0].into_iter().enumerate() {
            let _ = scroller.on_pixel_scroll(
                t3 + Duration::from_millis(i as u64 * 8),
                400.0,
                300.0,
                0.0,
                dy,
                GesturePhase::Changed,
                0,
            );
        }
        now2 = t3 + Duration::from_millis(56);
        let (launch2, _) = scroller.tick(now2, frame);
        assert!(
            launch2[1].wheel.dy < launch[1].wheel.dy * 1.25,
            "rapid consecutive flick must compound velocity cleanly: {} vs {}",
            launch2[1].wheel.dy,
            launch[1].wheel.dy
        );
    }

    #[test]
    fn two_finger_hold_begin_immediately_halts_kinetic_coast() {
        let t0 = Instant::now();
        let frame = Duration::from_millis(8);
        let mut scroller = KineticScroller::default();

        // Launch a fast downward fling.
        for (i, dy) in [-60.0f32, -110.0, -140.0, -150.0].into_iter().enumerate() {
            let _ = scroller.on_pixel_scroll(
                t0 + Duration::from_millis(i as u64 * 8),
                400.0,
                300.0,
                0.0,
                dy,
                GesturePhase::Changed,
                0,
            );
        }
        // Explicit wl_pointer::AxisStop -> Ended launches momentum immediately without waiting.
        let t_end = t0 + Duration::from_millis(32);
        let (end_ev, next) =
            scroller.on_pixel_scroll(t_end, 400.0, 300.0, 0.0, 0.0, GesturePhase::Ended, 0);
        assert!(scroller.is_coasting());
        assert_eq!(next, KineticNext::Wait(Duration::ZERO));
        assert!(end_ev.iter().any(
            |e| e.wheel.phase == GesturePhase::Ended && e.wheel.momentum == GesturePhase::None
        ));

        // Advance one coast frame so Blink has momentum_started = true.
        let t_coast = t_end + Duration::from_millis(8);
        let (coast_ev, _) = scroller.tick(t_coast, frame);
        assert!(
            coast_ev
                .iter()
                .any(|e| e.wheel.momentum == GesturePhase::Began)
        );
        assert!(scroller.is_coasting());

        // User places two fingers stationary on the touchpad -> Wayland zwp_pointer_gesture_hold_v1::Begin
        // arrives as (0, 0, GesturePhase::Began). Coasting must halt immediately.
        let t_hold = t_coast + Duration::from_millis(24);
        let (halt_ev, halt_next) =
            scroller.on_pixel_scroll(t_hold, 400.0, 300.0, 0.0, 0.0, GesturePhase::Began, 0);
        assert!(
            !scroller.is_coasting(),
            "two-finger hold must stop coasting immediately"
        );
        assert_eq!(halt_next, KineticNext::Idle);
        assert_eq!(halt_ev.len(), 1);
        assert_eq!(halt_ev[0].wheel.momentum, GesturePhase::Cancelled);

        // Subsequent ticks emit zero scroll.
        let (after_ev, after_next) = scroller.tick(t_hold + Duration::from_millis(16), frame);
        assert!(after_ev.is_empty());
        assert_eq!(after_next, KineticNext::Idle);
    }
}
