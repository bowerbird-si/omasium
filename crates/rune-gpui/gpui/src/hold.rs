//! Fingers coming to rest on a touchpad, which should stop a page that is still gliding.
//!
//! Wayland tells of this with a hold gesture, and Rune doesn't ask for those. This asks for them on
//! Rune's own connection, with an event queue of its own. Nothing waits on that queue: Rune reads
//! the connection for everyone, and it only matters while something glides, when the app is awake
//! for every frame anyway.
use std::cell::RefCell;

use rune::raw_window_handle::{HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use wayland_client::backend::Backend;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_pointer::WlPointer,
    wl_registry::{self, WlRegistry},
    wl_seat::{self, Capability, WlSeat},
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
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
    /// The Wayland surfaces where fingers came to rest.
    rested: Vec<usize>,
}
struct Seat {
    name: u32,
    seat: WlSeat,
    /// Asked for once the seat says it has a pointer. The compositor hangs up on whoever asks
    /// one that doesn't.
    hold: Option<(WlPointer, ZwpPointerGestureHoldV1)>,
}
/// The version that can release a seat. Pointers can be from version 3.
const RELEASES: u32 = 5;

impl Seat {
    fn drop_hold(&mut self) {
        if let Some((pointer, hold)) = self.hold.take() {
            hold.destroy();
            if pointer.version() >= 3 {
                pointer.release();
            }
        }
    }
}
impl State {
    fn add_seat(
        &mut self,
        registry: &WlRegistry,
        (name, version): (u32, u32),
        handle: &QueueHandle<Self>,
    ) {
        self.seats.push(Seat {
            name,
            seat: registry.bind(name, version.min(RELEASES), handle, ()),
            hold: None,
        });
    }
    fn remove_seat(&mut self, name: u32) {
        if let Some(at) = self.seats.iter().position(|s| s.name == name) {
            let mut gone = self.seats.swap_remove(at);
            gone.drop_hold();
            if gone.seat.version() >= RELEASES {
                gone.seat.release();
            }
        }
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
        rested: Vec::new(),
    };
    for global in globals.contents().clone_list() {
        if global.interface == "wl_seat" {
            state.add_seat(globals.registry(), (global.name, global.version), &handle);
        }
    }
    connection.flush().ok()?;
    Some((connection, queue, state))
}

/// Where fingers came to rest since the last call, as [`surface`] has it.
pub(crate) fn rested() -> Vec<usize> {
    HOLD.with_borrow_mut(|hold| {
        let Asked::Yes(connection, queue, state) = hold else {
            return Vec::new();
        };
        match queue.dispatch_pending(state) {
            Ok(0) => {}
            // A seat may just have got its pointer, or gone.
            Ok(_) => {
                let _ = connection.flush();
            }
            Err(_) => {
                *hold = Asked::Never;
                return Vec::new();
            }
        }
        std::mem::take(&mut state.rested)
    })
}

/// The Wayland surface of `window`, for telling it from others.
pub(crate) fn surface(window: &rune::WindowHandle) -> Option<usize> {
    let native = window.native_window()?;
    match native.window_handle().ok()?.as_raw() {
        RawWindowHandle::Wayland(w) => Some(w.surface.as_ptr() as usize),
        _ => None,
    }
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
        if let Event::Begin { surface, .. } = event {
            state.rested.push(surface.id().as_ptr() as usize);
        }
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
            known.drop_hold();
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
                name,
                interface,
                version,
            } if interface == "wl_seat" => state.add_seat(registry, (name, version), handle),
            wl_registry::Event::GlobalRemove { name } => state.remove_seat(name),
            _ => {}
        }
    }
}
delegate_noop!(State: ignore WlPointer);
delegate_noop!(State: ignore ZwpPointerGesturesV1);
