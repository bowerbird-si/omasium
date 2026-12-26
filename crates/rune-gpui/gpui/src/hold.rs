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
use wayland_client::protocol::{wl_pointer::WlPointer, wl_registry::WlRegistry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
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
    Yes(EventQueue<State>, State),
}
#[derive(Default)]
struct State {
    began: bool,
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
                Ok(Some((queue, state))) => Asked::Yes(queue, state),
                Ok(None) => Asked::Never,
                Err(_) => Asked::No,
            };
        }
    });
}
fn ask(display: Backend) -> Option<(EventQueue<State>, State)> {
    let connection = Connection::from_backend(display);
    let (globals, queue) = registry_queue_init::<State>(&connection).ok()?;
    let handle = queue.handle();
    let gestures: ZwpPointerGesturesV1 = globals.bind(&handle, HOLDS..=HOLDS, ()).ok()?;
    let seat: WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;
    let pointer = seat.get_pointer(&handle, ());
    gestures.get_hold_gesture(&pointer, &handle, ());
    connection.flush().ok()?;
    Some((queue, State::default()))
}

/// Whether fingers came to rest since the last call.
pub(crate) fn began() -> bool {
    HOLD.with_borrow_mut(|hold| match hold {
        Asked::Yes(queue, state) => {
            if queue.dispatch_pending(state).is_err() {
                *hold = Asked::Never;
                return false;
            }
            std::mem::take(&mut state.began)
        }
        _ => false,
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
impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(State: ignore WlSeat);
delegate_noop!(State: ignore WlPointer);
delegate_noop!(State: ignore ZwpPointerGesturesV1);
