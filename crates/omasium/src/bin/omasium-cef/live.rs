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
use omasium::{Control, Event, Route, Update, Viewport, pixel_bytes, receive, send};

use super::{input, pages};

struct Bridge {
    socket: UnixStream,
    viewport: Mutex<Viewport>,
    document: AtomicU64,
    ime: Mutex<input::ImeTracker>,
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
            self.state.ime.lock().unwrap().reset_for_document();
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
        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            selected_range: Option<&Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            if self.state.document() == 0 { return; }
            input::handle_ime_composition_range_changed(
                selected_range,
                character_bounds,
                |update| self.state.report(update, &[]),
            );
        }
        fn on_text_selection_changed(
            &self,
            _browser: Option<&mut Browser>,
            selected_text: Option<&CefString>,
            selected_range: Option<&Range>,
        ) {
            if self.state.document() == 0 { return; }
            input::handle_text_selection_changed(
                selected_text,
                selected_range,
                &self.state.ime,
                |update| self.state.report(update, &[]),
            );
        }
        fn on_virtual_keyboard_requested(
            &self,
            _browser: Option<&mut Browser>,
            input_mode: TextInputMode,
        ) {
            if self.state.document() == 0 { return; }
            input::handle_virtual_keyboard_requested(
                input_mode,
                &self.state.ime,
                |update| self.state.report(update, &[]),
            );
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
                    // A scale-only change can leave CEF's backing size unchanged.
                    // GPUI has retired the old image and waits for a new paint
                    // before enabling input, even on a static page.
                    if old.scale != view.scale {
                        host.invalidate(PaintElementType::VIEW);
                    }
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
                Some(Control::Input(document, input_event)) => {
                    if *document == self.state.document() {
                        input::dispatch_input(
                            &browser,
                            &host,
                            input_event,
                            &self.state.ime,
                            |update| self.state.report(update, &[]),
                        );
                    }
                }
            }
        }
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
        ime: Mutex::new(input::ImeTracker::default()),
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
