//! The class (Wayland `app_id`) of a window, which desktop rules go by: a floating video floats
//! because of it. Rune gives windows that share their state the process's class and has no call to
//! change one, so this sends the request on Rune's own connection.
use rune::raw_window_handle::RawDisplayHandle;
use rune_window::platform::wayland::WindowExtWayland;
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::{Connection, Proxy};
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;

/// Whether `window` was there to be told, or never will be.
pub(crate) fn set(window: &rune::WindowHandle, class: &str) -> bool {
    let Some(native) = window.native_window() else {
        return false;
    };
    let Some(toplevel) = native.xdg_toplevel() else {
        return true; // Not Wayland.
    };
    window
        .with_raw_display_handle(|display| {
            let RawDisplayHandle::Wayland(display) = display.as_raw() else {
                return;
            };
            // SAFETY: Rune keeps the display open while it has windows, and `native` keeps this
            // one's toplevel.
            let (backend, id) = unsafe {
                (
                    Backend::from_foreign_display(display.display.as_ptr().cast()),
                    ObjectId::from_ptr(XdgToplevel::interface(), toplevel.as_ptr().cast()),
                )
            };
            let connection = Connection::from_backend(backend);
            if let Ok(toplevel) = id
                .map_err(drop)
                .and_then(|id| XdgToplevel::from_id(&connection, id).map_err(drop))
            {
                toplevel.set_app_id(class.to_owned());
                let _ = connection.flush();
            }
        })
        .is_ok()
}
