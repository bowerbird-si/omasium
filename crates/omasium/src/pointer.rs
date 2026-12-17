//! Top-down pointer routing, overlay no-click-through suppression, popup
//! invalidation and drag/selection capture state machine.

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
}
