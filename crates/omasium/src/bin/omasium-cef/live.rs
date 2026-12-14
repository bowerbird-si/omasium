//! One windowless browser. CEF owns the main thread and blocks in its native
//! pump. The socket reader only posts UI tasks, including the final close.
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::thread;

use anyhow::{Context, Result, ensure};
use cef::*;
use omasium::{
    Control, Event, Input, Pointer, Route, Update, Viewport, pixel_bytes, receive, send,
};

use super::pages;

struct Bridge {
    socket: UnixStream,
    viewport: Mutex<Viewport>,
    document: AtomicU64,
}

impl Bridge {
    fn document(&self) -> u64 {
        self.document.load(Ordering::Relaxed)
    }

    // Only the CEF UI thread writes. A disconnected host also wakes the
    // command reader, which schedules close outside the current callback.
    fn report(&self, kind: Update, pixels: &[u8]) {
        let event = Event {
            document: self.document(),
            kind,
        };
        if send(&self.socket, &event)
            .and_then(|_| (&self.socket).write_all(pixels))
            .is_err()
        {
            let _ = self.socket.shutdown(Shutdown::Both);
        }
    }

    fn rect(&self) -> Rect {
        let view = *self.viewport.lock().unwrap();
        Rect {
            width: view.width,
            height: view.height,
            ..Default::default()
        }
    }
}

wrap_client! {
    struct LiveClient { state: Arc<Bridge> }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(View::new(self.state.clone())) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(Display::new(self.state.clone())) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(Loads::new(self.state.clone())) }
        fn request_handler(&self) -> Option<RequestHandler> { Some(Requests::new(self.state.clone())) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(Lifetime::new()) }
    }
}

wrap_life_span_handler! {
    struct Lifetime;
    impl LifeSpanHandler {
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            quit_message_loop();
        }
    }
}

wrap_request_handler! {
    struct Requests { state: Arc<Bridge> }
    impl RequestHandler {
        fn on_before_browse(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>,
            request: Option<&mut Request>, _gesture: i32, _redirect: i32) -> i32 {
            i32::from(!frame.is_some_and(|f| f.is_main() != 0)
                || request.as_deref().and_then(pages::route).is_none())
        }
        fn on_render_process_terminated(&self, _browser: Option<&mut Browser>,
            _status: TerminationStatus, code: i32, _error: Option<&CefString>) {
            self.state.report(Update::RendererExited(code), &[]);
        }
    }
}

wrap_load_handler! {
    struct Loads { state: Arc<Bridge> }
    impl LoadHandler {
        fn on_loading_state_change(&self, _browser: Option<&mut Browser>, busy: i32, back: i32, forward: i32) {
            self.state.report(Update::Loading { busy: busy != 0, back: back != 0, forward: forward != 0 }, &[]);
        }
        // OnLoadStart fires after commit. Never publish a requested or provisional URL.
        fn on_load_start(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>,
            _transition: TransitionType) {
            let Some(frame) = frame.filter(|f| f.is_main() != 0) else { return };
            let url = CefString::from(&frame.url()).to_string();
            self.state.document.fetch_add(1, Ordering::Relaxed);
            let update = Route::resolve(&url).map(Update::Committed)
                .unwrap_or_else(|| Update::Failed("Unexpected local origin".into()));
            self.state.report(update, &[]);
        }
        fn on_load_error(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>,
            code: Errorcode, error: Option<&CefString>, _url: Option<&CefString>) {
            if code != Errorcode::ABORTED && frame.is_some_and(|f| f.is_main() != 0) {
                let reason = error.map(ToString::to_string).unwrap_or_else(|| "Load failed".into());
                self.state.report(Update::Failed(reason), &[]);
            }
        }
    }
}

wrap_display_handler! {
    struct Display { state: Arc<Bridge> }
    impl DisplayHandler {
        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            if let Some(title) = title {
                self.state.report(Update::Title(title.to_string()), &[]);
            }
        }
    }
}

wrap_render_handler! {
    struct View { state: Arc<Bridge> }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect { *rect = self.state.rect(); }
        }
        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> i32 {
            let Some(info) = info else { return 0 };
            info.device_scale_factor = self.state.viewport.lock().unwrap().scale;
            info.rect = self.state.rect();
            info.available_rect = info.rect.clone();
            1
        }
        fn on_paint(&self, _browser: Option<&mut Browser>, kind: PaintElementType,
            _dirty: Option<&[Rect]>, buffer: *const u8, width: i32, height: i32) {
            if kind != PaintElementType::VIEW || buffer.is_null() || self.state.document() == 0 { return; }
            let viewport = *self.state.viewport.lock().unwrap();
            let matches = |physical: i32, logical: i32| {
                (physical as f32 - logical as f32 * viewport.scale).abs() < 1.
            };
            // Some Linux OSR surfaces initially return logical pixels even
            // when the compositor reports a scale factor greater than one.
            if (width, height) != (viewport.width, viewport.height)
                && !(matches(width, viewport.width) && matches(height, viewport.height)) { return; }
            let (width, height) = (width as u32, height as u32);
            let Ok(size) = pixel_bytes(width, height) else {
                self.state.report(Update::Failed("Window exceeds software frame limit".into()), &[]);
                return;
            };
            // SAFETY: CEF owns the width * height BGRA buffer until OnPaint returns.
            let bytes = unsafe { std::slice::from_raw_parts(buffer, size) };
            self.state.report(Update::Paint { viewport, width, height }, bytes);
        }
    }
}

wrap_task! {
    struct Dispatch { id: i32, state: Arc<Bridge>, command: Option<Control> }
    impl Task {
        fn execute(&self) {
            let Some(browser) = browser_host_get_browser_by_identifier(self.id) else { return };
            let Some(host) = browser.host() else { return };
            match &self.command {
                None => host.close_browser(1),
                Some(Control::Resize(view)) => {
                    let old = std::mem::replace(&mut *self.state.viewport.lock().unwrap(), *view);
                    if old.scale != view.scale { host.notify_screen_info_changed(); }
                    host.was_resized();
                }
                Some(Control::Navigate(route)) => {
                    if let Some(frame) = browser.main_frame() {
                        frame.load_url(Some(&route.url().into()));
                    }
                }
                Some(Control::Reload) => browser.reload(),
                Some(Control::Back) => browser.go_back(),
                Some(Control::Forward) => browser.go_forward(),
                Some(Control::Focus(focused)) => host.set_focus(i32::from(*focused)),
                Some(Control::Input(document, input)) => {
                    if *document == self.state.document() { dispatch_input(&host, input); }
                }
            }
        }
    }
}

fn dispatch_input(host: &BrowserHost, input: &Input) {
    match input {
        Input::Pointer {
            x,
            y,
            modifiers,
            action,
        } => {
            let event = MouseEvent {
                x: *x,
                y: *y,
                modifiers: *modifiers,
            };
            match *action {
                Pointer::Move | Pointer::Leave => host.send_mouse_move_event(
                    Some(&event),
                    i32::from(matches!(action, Pointer::Leave)),
                ),
                Pointer::Left { up, count } => host.send_mouse_click_event(
                    Some(&event),
                    MouseButtonType::LEFT,
                    i32::from(up),
                    count,
                ),
                Pointer::Scroll { dx, dy } => host.send_mouse_wheel_event(Some(&event), dx, dy),
            }
        }
        Input::Key {
            down,
            key,
            text,
            modifiers,
        } => {
            let mut event = KeyEvent {
                type_: if *down {
                    KeyEventType::RAWKEYDOWN
                } else {
                    KeyEventType::KEYUP
                },
                windows_key_code: virtual_key(key),
                modifiers: *modifiers,
                ..Default::default()
            };
            host.send_key_event(Some(&event));
            if *down
                && modifiers
                    & (sys::cef_event_flags_t::EVENTFLAG_CONTROL_DOWN.0
                        | sys::cef_event_flags_t::EVENTFLAG_ALT_DOWN.0)
                    == 0
            {
                for unit in text.encode_utf16() {
                    event.type_ = KeyEventType::CHAR;
                    event.windows_key_code = unit.into();
                    event.character = unit;
                    event.unmodified_character = unit;
                    host.send_key_event(Some(&event));
                }
            }
        }
    }
}

fn virtual_key(key: &str) -> i32 {
    match key {
        "backspace" => 8,
        "tab" => 9,
        "enter" => 13,
        "escape" => 27,
        "space" => 32,
        "pageup" => 33,
        "pagedown" => 34,
        "end" => 35,
        "home" => 36,
        "left" => 37,
        "up" => 38,
        "right" => 39,
        "down" => 40,
        "delete" => 46,
        // Punctuation must never alias navigation keys (e.g. '.' is 46,
        // which is VK_DELETE). Printable characters arrive via CHAR.
        _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => {
            key.as_bytes()[0].to_ascii_uppercase().into()
        }
        _ => 0,
    }
}

pub fn run() -> Result<()> {
    ensure!(pages::register(), "could not register local pages");
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let (route, viewport): (Route, Viewport) = receive(&socket)?;
    let state = Arc::new(Bridge {
        socket,
        viewport: Mutex::new(viewport),
        document: AtomicU64::new(0),
    });
    let mut client = LiveClient::new(state.clone());
    let browser = browser_host_create_browser_sync(
        Some(&WindowInfo::default().set_as_windowless(0)),
        Some(&mut client),
        Some(&route.url().into()),
        Some(&BrowserSettings {
            windowless_frame_rate: 30,
            ..Default::default()
        }),
        None,
        None,
    )
    .context("could not create windowless browser")?;
    let id = browser.identifier();
    let host = browser.host().context("missing browser host")?;
    host.notify_screen_info_changed();
    host.set_focus(1);
    let reader = state.clone();
    let input = thread::spawn(move || {
        loop {
            let command = receive(&reader.socket).ok();
            let closing = command.is_none();
            let mut task = Dispatch::new(id, reader.clone(), command);
            if post_task(ThreadId::UI, Some(&mut task)) == 0 || closing {
                break;
            }
        }
    });
    run_message_loop();
    let _ = state.socket.shutdown(Shutdown::Both);
    let _ = input.join();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punctuation_cannot_become_a_navigation_key() {
        for key in ["!", "(", ")", ".", "%", "#", "é"] {
            assert_eq!(virtual_key(key), 0);
        }
        assert_eq!(virtual_key("delete"), 46);
        assert_eq!(virtual_key("a"), 65);
    }
}
