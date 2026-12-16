//! CEF 158 portable pointer, wheel, gesture and cursor translation.
use cef::*;
use omasium::pointer::{
    CursorKind, GestureKind, GesturePhase, PointerAction, PointerButton, ScrollUnits,
};

pub fn cursor_kind(cursor: CursorType) -> CursorKind {
    match cursor {
        CursorType::HAND => CursorKind::Pointer,
        CursorType::IBEAM => CursorKind::Text,
        CursorType::VERTICALTEXT => CursorKind::VerticalText,
        CursorType::CROSS => CursorKind::Crosshair,
        CursorType::GRAB => CursorKind::Grab,
        CursorType::GRABBING => CursorKind::Grabbing,
        CursorType::WESTRESIZE => CursorKind::ResizeW,
        CursorType::EASTRESIZE => CursorKind::ResizeE,
        CursorType::EASTWESTRESIZE => CursorKind::ResizeEW,
        CursorType::NORTHRESIZE => CursorKind::ResizeN,
        CursorType::SOUTHRESIZE => CursorKind::ResizeS,
        CursorType::NORTHSOUTHRESIZE => CursorKind::ResizeNS,
        CursorType::NORTHWESTRESIZE
        | CursorType::SOUTHEASTRESIZE
        | CursorType::NORTHWESTSOUTHEASTRESIZE => CursorKind::ResizeNWSE,
        CursorType::NORTHEASTRESIZE
        | CursorType::SOUTHWESTRESIZE
        | CursorType::NORTHEASTSOUTHWESTRESIZE => CursorKind::ResizeNESW,
        CursorType::COLUMNRESIZE => CursorKind::ResizeCol,
        CursorType::ROWRESIZE => CursorKind::ResizeRow,
        CursorType::NOTALLOWED | CursorType::NODROP | CursorType::DND_NONE => {
            CursorKind::NotAllowed
        }
        CursorType::ALIAS | CursorType::DND_LINK => CursorKind::Alias,
        CursorType::COPY | CursorType::DND_COPY => CursorKind::Copy,
        CursorType::CONTEXTMENU => CursorKind::ContextMenu,
        _ => CursorKind::Default,
    }
}

fn cef_button(button: PointerButton) -> MouseButtonType {
    match button {
        PointerButton::Left => MouseButtonType::LEFT,
        PointerButton::Middle => MouseButtonType::MIDDLE,
        PointerButton::Right => MouseButtonType::RIGHT,
        PointerButton::Back => MouseButtonType::BACK,
        PointerButton::Forward => MouseButtonType::FORWARD,
    }
}

fn held_primary_button(modifiers: u32) -> MouseButtonType {
    if modifiers & omasium::pointer::FLAG_LEFT_BUTTON != 0 {
        MouseButtonType::LEFT
    } else if modifiers & omasium::pointer::FLAG_RIGHT_BUTTON != 0 {
        MouseButtonType::RIGHT
    } else if modifiers & omasium::pointer::FLAG_MIDDLE_BUTTON != 0 {
        MouseButtonType::MIDDLE
    } else {
        MouseButtonType::NONE
    }
}

fn cef_scroll_units(units: ScrollUnits) -> GestureScrollUnits {
    match units {
        ScrollUnits::PrecisePixel => GestureScrollUnits::PRECISE_PIXEL,
        ScrollUnits::Pixel => GestureScrollUnits::PIXEL,
        ScrollUnits::Page => GestureScrollUnits::PAGE,
    }
}

fn cef_wheel_phase(phase: GesturePhase) -> WheelEventPhase {
    match phase {
        GesturePhase::None => WheelEventPhase::NONE,
        GesturePhase::Began => WheelEventPhase::BEGAN,
        GesturePhase::Changed => WheelEventPhase::CHANGED,
        GesturePhase::Ended => WheelEventPhase::ENDED,
        GesturePhase::Cancelled => WheelEventPhase::CANCELLED,
    }
}

fn sanitize(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

pub fn dispatch_pointer(
    host: &BrowserHost,
    x: f32,
    y: f32,
    modifiers: u32,
    action: &PointerAction,
) {
    let x = sanitize(x);
    let y = sanitize(y);
    match *action {
        PointerAction::Move => {
            let button = held_primary_button(modifiers);
            let event = MouseInputEvent {
                type_: MouseInputEventType::MOVE,
                modifiers,
                x,
                y,
                screen_x: x,
                screen_y: y,
                button,
                pointer_type: PointerType::MOUSE,
                pointer_id: i32::MAX,
                pressure: if button == MouseButtonType::NONE {
                    0.0
                } else {
                    0.5
                },
                device_id: -1,
                ..Default::default()
            };
            host.send_mouse_event(Some(&event));
        }
        PointerAction::Leave => {
            let event = MouseInputEvent {
                type_: MouseInputEventType::LEAVE,
                modifiers,
                x,
                y,
                screen_x: x,
                screen_y: y,
                button: MouseButtonType::NONE,
                pointer_type: PointerType::MOUSE,
                pointer_id: i32::MAX,
                device_id: -1,
                ..Default::default()
            };
            host.send_mouse_event(Some(&event));
        }
        PointerAction::Button {
            button,
            down,
            count,
        } => {
            let event = MouseInputEvent {
                type_: if down {
                    MouseInputEventType::DOWN
                } else {
                    MouseInputEventType::UP
                },
                modifiers,
                x,
                y,
                screen_x: x,
                screen_y: y,
                button: cef_button(button),
                click_count: count.max(1),
                pointer_type: PointerType::MOUSE,
                pointer_id: i32::MAX,
                pressure: if down { 0.5 } else { 0.0 },
                device_id: -1,
                ..Default::default()
            };
            host.send_mouse_event(Some(&event));
        }
        PointerAction::Wheel(wheel) => {
            let event = WheelInputEvent {
                modifiers,
                x,
                y,
                screen_x: x,
                screen_y: y,
                delta_x: sanitize(wheel.dx),
                delta_y: sanitize(wheel.dy),
                wheel_ticks_x: sanitize(wheel.ticks_x),
                wheel_ticks_y: sanitize(wheel.ticks_y),
                delta_units: cef_scroll_units(wheel.units),
                phase: cef_wheel_phase(wheel.phase),
                momentum_phase: cef_wheel_phase(wheel.momentum),
                ..Default::default()
            };
            host.send_wheel_event(Some(&event));
        }
        PointerAction::Gesture { kind } => {
            let mut event = GestureInputEvent {
                modifiers,
                x,
                y,
                screen_x: x,
                screen_y: y,
                source_device: GestureDevice::TOUCHPAD,
                primary_pointer_type: PointerType::UNKNOWN,
                ..Default::default()
            };
            match kind {
                GestureKind::PinchBegin => {
                    event.type_ = GestureInputEventType::PINCH_BEGIN;
                    event.needs_wheel_event = 1;
                }
                GestureKind::PinchUpdate { scale } => {
                    event.type_ = GestureInputEventType::PINCH_UPDATE;
                    event.scale = if scale.is_finite() && scale > 0.0 {
                        scale
                    } else {
                        1.0
                    };
                    event.needs_wheel_event = 1;
                }
                GestureKind::PinchEnd => {
                    event.type_ = GestureInputEventType::PINCH_END;
                    event.needs_wheel_event = 1;
                }
                GestureKind::ScrollBegin { dx, dy, units } => {
                    event.type_ = GestureInputEventType::SCROLL_BEGIN;
                    event.delta_x = sanitize(dx);
                    event.delta_y = sanitize(dy);
                    event.delta_units = cef_scroll_units(units);
                    event.inertial_phase = 1;
                }
                GestureKind::ScrollUpdate { dx, dy, units } => {
                    event.type_ = GestureInputEventType::SCROLL_UPDATE;
                    event.delta_x = sanitize(dx);
                    event.delta_y = sanitize(dy);
                    event.delta_x_unconstrained = event.delta_x;
                    event.delta_y_unconstrained = event.delta_y;
                    event.delta_units = cef_scroll_units(units);
                    event.inertial_phase = 1;
                }
                GestureKind::ScrollEnd => {
                    event.type_ = GestureInputEventType::SCROLL_END;
                    event.inertial_phase = 1;
                }
            }
            host.send_gesture_event(Some(&event));
        }
    }
}
