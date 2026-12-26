//! Fingers coming to rest on a touchpad, which should stop a page that is still gliding.
//!
//! Wayland tells of this with a hold gesture, and Rune doesn't ask for those. This asks for them on
//! Rune's own connection, with an event queue of its own. Nothing waits on that queue: Rune reads
//! the connection for everyone, and it only matters while something glides, when the app is awake
//! for every frame anyway.
use std::cell::RefCell;

use rune::raw_window_handle::RawDisplayHandle;
use wayland_client::backend::Backend;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_pointer::WlPointer,
    wl_registry::{self, WlRegistry},
    wl_seat::{self, Capability, WlSeat},
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_hold_v1::{Event, ZwpPointerGestureHoldV1},
    zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
};

/// The version hold gestures came with.
const HOLDS: u32 = 3;

thread_local! {
    static HOLD: RefCell<Asked> = const { RefCell::new(Asked::No) };
}
enum Asked {
    No,
    /// The compositor has no hold gestures, or this isn't Wayland.
    Never,
    Yes(Connection, EventQueue<State>, State),
}
struct State {
    gestures: ZwpPointerGesturesV1,
    /// Every seat by its global name, as any of them may be the one with the touchpad.
    seats: Vec<Seat>,
    began: bool,
}
struct Seat {
    name: u32,
    seat: WlSeat,
    /// Asked for once the seat says it has a pointer. The compositor hangs up on whoever asks
    /// one that doesn't.
    hold: Option<(WlPointer, ZwpPointerGestureHoldV1)>,
}
impl State {
    fn add_seat(&mut self, registry: &WlRegistry, name: u32, handle: &QueueHandle<Self>) {
        self.seats.push(Seat {
            name,
            // The first version has no way to release it, nor events that nothing here reads.
            seat: registry.bind(name, 1, handle, ()),
            hold: None,
        });
    }
}

/// Asks for hold gestures, the first time.
pub(crate) fn listen(window: &rune::WindowHandle) {
    HOLD.with_borrow_mut(|hold| {
        if matches!(hold, Asked::No) {
            let asked = window.with_raw_display_handle(|display| match display.as_raw() {
                // SAFETY: Rune keeps the display open until `forget`.
                RawDisplayHandle::Wayland(d) => {
                    ask(unsafe { Backend::from_foreign_display(d.display.as_ptr().cast()) })
                }
                _ => None,
            });
            *hold = match asked {
                Ok(Some((connection, queue, state))) => Asked::Yes(connection, queue, state),
                Ok(None) => Asked::Never,
                Err(_) => Asked::No,
            };
        }
    });
}
fn ask(display: Backend) -> Option<(Connection, EventQueue<State>, State)> {
    let connection = Connection::from_backend(display);
    let (globals, queue) = registry_queue_init::<State>(&connection).ok()?;
    let handle = queue.handle();
    let mut state = State {
        gestures: globals.bind(&handle, HOLDS..=HOLDS, ()).ok()?,
        seats: Vec::new(),
        began: false,
    };
    for global in globals.contents().clone_list() {
        if global.interface == "wl_seat" {
            state.add_seat(globals.registry(), global.name, &handle);
        }
    }
    connection.flush().ok()?;
    Some((connection, queue, state))
}

/// Whether fingers came to rest since the last call.
pub(crate) fn began() -> bool {
    HOLD.with_borrow_mut(|hold| {
        let Asked::Yes(connection, queue, state) = hold else {
            return false;
        };
        match queue.dispatch_pending(state) {
            Ok(0) => {}
            // A seat may just have got its pointer.
            Ok(_) => {
                let _ = connection.flush();
            }
            Err(_) => {
                *hold = Asked::Never;
                return false;
            }
        }
        std::mem::take(&mut state.began)
    })
}

/// Goes before Rune closes the display.
pub(crate) fn forget() {
    HOLD.with_borrow_mut(|hold| *hold = Asked::Never);
}

impl Dispatch<ZwpPointerGestureHoldV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpPointerGestureHoldV1,
        event: Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.began |= matches!(event, Event::Begin { .. });
    }
}
impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        (): &(),
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(can),
        } = event
        else {
            return;
        };
        let Some(known) = state.seats.iter_mut().find(|s| s.seat == *seat) else {
            return;
        };
        if !can.contains(Capability::Pointer) {
            if let Some((_, hold)) = known.hold.take() {
                hold.destroy();
            }
        } else if known.hold.is_none() {
            let pointer = seat.get_pointer(handle, ());
            let hold = state.gestures.get_hold_gesture(&pointer, handle, ());
            known.hold = Some((pointer, hold));
        }
    }
}
impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name, interface, ..
            } if interface == "wl_seat" => state.add_seat(registry, name, handle),
            wl_registry::Event::GlobalRemove { name } => state.seats.retain(|s| s.name != name),
            _ => {}
        }
    }
}
delegate_noop!(State: ignore WlPointer);
delegate_noop!(State: ignore ZwpPointerGesturesV1);
