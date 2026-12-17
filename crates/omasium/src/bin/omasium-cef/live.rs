//! One windowless browser. CEF owns the main thread and blocks in its native
//! pump. The socket reader only posts UI tasks, including the final close.
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use cef::*;
use omasium::frame_protocol::{ConsumerMessage, GeometryRevision};
use omasium::geometry::LogicalRect;
use omasium::pointer::CursorKind;
use omasium::{
    Control, DEFAULT_FRAME_RATE, Event, FRAME_RATE_ENV, Input, MAX_FRAME_RATE, PageLayout, Route,
    ScaleMode, Update, is_incomplete_bgra, pixel_bytes, receive, send,
};

#[cfg(target_os = "linux")]
use super::accelerated;
use super::{accessibility::A11yBridge, input, pages, pointer};

// Wait briefly after a scale change before accepting logical 1× frames as a
// software fallback so in-flight frames from the retired 1× layout are dropped.
const SCALE_FALLBACK_GRACE: Duration = Duration::from_millis(350);

struct LayoutState {
    layout: PageLayout,
    zoom_level: f64,
    awaiting_exact_since: Option<Instant>,
    using_scale_fallback: bool,
    painted_revision: u64,
}

impl LayoutState {
    fn new(layout: PageLayout) -> Self {
        Self {
            awaiting_exact_since: layout.expects_scaled_pixels().then(Instant::now),
            layout,
            zoom_level: 0.0,
            using_scale_fallback: false,
            painted_revision: 0,
        }
    }

    fn apply_resize(&mut self, next: PageLayout) -> Option<PageLayout> {
        if next.revision <= self.layout.revision {
            return None;
        }
        let prev = std::mem::replace(&mut self.layout, next);
        self.awaiting_exact_since = next.expects_scaled_pixels().then(Instant::now);
        self.using_scale_fallback = false;
        Some(prev)
    }

    fn accept_paint(
        &mut self,
        width: u32,
        height: u32,
        now: Instant,
    ) -> Option<(PageLayout, ScaleMode, bool)> {
        let layout = self.layout;
        match layout.classify_paint(width, height)? {
            ScaleMode::Exact => {
                self.awaiting_exact_since = None;
                self.using_scale_fallback = false;
                Some((layout, ScaleMode::Exact, false))
            }
            ScaleMode::FallbackLogical => {
                let grace_elapsed = self.awaiting_exact_since.is_none_or(|since| {
                    now.saturating_duration_since(since) >= SCALE_FALLBACK_GRACE
                });
                if !grace_elapsed {
                    return None;
                }
                let first_fallback = !self.using_scale_fallback;
                self.using_scale_fallback = true;
                Some((layout, ScaleMode::FallbackLogical, first_fallback))
            }
        }
    }
}

#[derive(Default)]
struct PopupState {
    id: u64,
    visible: bool,
    rect: Option<LogicalRect>,
    pending_rect: Option<LogicalRect>,
}

struct Bridge {
    socket: UnixStream,
    state: Mutex<LayoutState>,
    popup: Mutex<PopupState>,
    cursor: Mutex<CursorKind>,
    document: AtomicU64,
    ime: Mutex<input::ImeTracker>,
    #[cfg(target_os = "linux")]
    accelerated: Option<Mutex<accelerated::AcceleratedBridge>>,
    a11y: Arc<A11yBridge>,
}

impl Bridge {
    fn document(&self) -> u64 {
        self.document.load(Ordering::Relaxed)
    }

    fn layout(&self) -> PageLayout {
        self.state.lock().unwrap().layout
    }

    // Only the CEF UI thread writes. A disconnected host also wakes the
    // command reader, which schedules close outside the current callback.
    fn report(&self, kind: Update, pixels: &[u8]) {
        self.report_for_document(self.document(), kind, pixels);
    }

    fn report_for_document(&self, document: u64, kind: Update, pixels: &[u8]) {
        let event = Event { document, kind };
        if send(&self.socket, &event)
            .and_then(|_| (&self.socket).write_all(pixels))
            .is_err()
        {
            let _ = self.socket.shutdown(Shutdown::Both);
        }
    }

    fn view_rect(&self) -> Rect {
        let layout = self.layout();
        Rect {
            width: layout.logical_width.max(1),
            height: layout.logical_height.max(1),
            ..Default::default()
        }
    }

    fn screen_rect(&self) -> Rect {
        let layout = self.layout();
        let (width, height) = layout.screen_bounds_dip();
        Rect {
            width: width.max(1),
            height: height.max(1),
            ..Default::default()
        }
    }

    fn schedule_fallback_check(self: &Arc<Self>, id: i32, layout: PageLayout) {
        if !layout.expects_scaled_pixels() {
            return;
        }
        let mut check = ScaleFallbackCheck::new(id, self.clone(), layout.revision);
        let delay = SCALE_FALLBACK_GRACE.as_millis() as i64 + 15;
        let _ = post_delayed_task(ThreadId::UI, Some(&mut check), delay);
    }
    fn reset_document_state(&self) {
        let mut popup = self.popup.lock().unwrap();
        popup.id = popup.id.saturating_add(1);
        popup.visible = false;
        popup.rect = None;
        popup.pending_rect = None;
        drop(popup);
        *self.cursor.lock().unwrap() = CursorKind::Default;
    }
}

wrap_client! {
    struct LiveClient { state: Arc<Bridge> }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(View::new(self.state.clone())) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(Display::new(self.state.clone())) }
        fn load_handler(&self) -> Option<LoadHandler> { Some(Loads::new(self.state.clone())) }
        fn request_handler(&self) -> Option<RequestHandler> { Some(Requests::new(self.state.clone())) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(Lifetime::new(self.state.clone())) }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> { Some(ContextMenus::new()) }
    }
}

wrap_life_span_handler! {
    struct Lifetime { state: Arc<Bridge> }
    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: i32,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: i32,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut i32>,
        ) -> i32 {
            // Keep target=_blank / window.open distinct from CEF popup widgets
            // on local fixture pages; on web pages navigate the active tab when
            // the target is a validated http(s) URL so links remain usable.
            if let (Some(browser), Some(target_url)) = (browser, target_url)
                && let Some(main_frame) = browser.main_frame()
            {
                let current_url = CefString::from(&main_frame.url()).to_string();
                let target = target_url.to_string();
                if matches!(Route::resolve_navigable(&current_url), Some(Route::Web(_)))
                    && matches!(Route::resolve_navigable(&target), Some(Route::Web(_)))
                {
                    main_frame.load_url(Some(&target.as_str().into()));
                }
            }
            1
        }
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.accelerated {
                accel.lock().unwrap().shutdown();
            }
            quit_message_loop();
        }
    }
}

wrap_context_menu_handler! {
    struct ContextMenus;
    impl ContextMenuHandler {
        fn on_before_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
        ) {
            if let Some(model) = model {
                model.clear();
            }
        }
        fn run_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _params: Option<&mut ContextMenuParams>,
            _model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> i32 {
            if let Some(callback) = callback {
                callback.cancel();
            }
            1
        }
    }
}

wrap_request_handler! {
    struct Requests { state: Arc<Bridge> }
    impl RequestHandler {
        fn on_before_browse(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>,
            request: Option<&mut Request>, _gesture: i32, _redirect: i32) -> i32 {
            let Some(frame) = frame else { return 1; };
            let Some(request) = request else { return 1; };
            let url = CefString::from(&request.url()).to_string();
            let allowed = if frame.is_main() != 0 {
                Route::resolve_navigable(&url).is_some()
            } else {
                matches!(Route::resolve_navigable(&url), Some(Route::Web(_)))
                    || url == "about:blank"
                    || url.starts_with("blob:https://")
                    || url.starts_with("blob:http://")
                    || url.starts_with("data:")
            };
            i32::from(!allowed)
        }
        fn on_render_process_terminated(&self, _browser: Option<&mut Browser>,
            _status: TerminationStatus, code: i32, _error: Option<&CefString>) {
            self.state.reset_document_state();
            self.state.a11y.on_renderer_exited();
            self.state.report(Update::RendererExited(code), &[]);
        }
    }
}

wrap_load_handler! {
    struct Loads { state: Arc<Bridge> }
    impl LoadHandler {
        fn on_loading_state_change(&self, browser: Option<&mut Browser>, busy: i32, back: i32, forward: i32) {
            self.state.report(Update::Loading { busy: busy != 0, back: back != 0, forward: forward != 0 }, &[]);
            #[cfg(target_os = "linux")]
            if busy == 0
                && let Some(accel) = &self.state.accelerated
            {
                let doc = self.state.document();
                accel
                    .lock()
                    .unwrap()
                    .on_document_loaded(doc, browser.as_deref());
            }
        }
        // OnLoadStart fires after commit. Never publish a requested or provisional URL.
        fn on_load_start(&self, browser: Option<&mut Browser>, frame: Option<&mut Frame>,
            _transition: TransitionType) {
            let Some(frame) = frame.filter(|f| f.is_main() != 0) else { return };
            let url = CefString::from(&frame.url()).to_string();
            let document = self.state.document.fetch_add(1, Ordering::Relaxed) + 1;
            self.state.ime.lock().unwrap().reset_for_document();
            let zoom_level = self.state.state.lock().unwrap().zoom_level;
            if zoom_level != 0.0
                && let Some(host) = browser.as_deref().and_then(|b| b.host())
            {
                host.set_zoom_level(zoom_level);
            }
            self.state.reset_document_state();
            let resolved = Route::resolve_navigable(&url);
            let is_local = resolved.as_ref().is_none_or(Route::is_local);
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.accelerated {
                accel.lock().unwrap().on_document_committed(document, is_local);
            }
            let update = resolved.map(Update::Committed)
                .unwrap_or_else(|| Update::Failed("Unsupported origin".into()));
            self.state.report(update, &[]);
            self.state.a11y.on_document_committed(document);
            if self.state.a11y.is_enabled()
                && let Some(host) = browser.and_then(|b| b.host())
            {
                host.set_accessibility_state(State::ENABLED);
            }
        }
        fn on_load_end(&self, browser: Option<&mut Browser>, frame: Option<&mut Frame>, _http_status: i32) {
            if !frame.is_some_and(|f| f.is_main() != 0) {
                return;
            }
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.accelerated {
                let doc = self.state.document();
                accel
                    .lock()
                    .unwrap()
                    .on_document_loaded(doc, browser.as_deref());
            }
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
        fn on_address_change(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            url: Option<&CefString>,
        ) {
            if !frame.is_some_and(|f| f.is_main() != 0) || self.state.document() == 0 {
                return;
            }
            if let Some(url) = url
                && let Some(route) = Route::resolve_navigable(&url.to_string())
            {
                self.state.report(Update::Address(route), &[]);
            }
        }
        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            if let Some(title) = title {
                self.state.report(Update::Title(title.to_string()), &[]);
            }
        }
        fn on_fullscreen_mode_change(&self, _browser: Option<&mut Browser>, fullscreen: i32) {
            self.state.report(Update::Fullscreen(fullscreen != 0), &[]);
        }
        fn on_cursor_change(
            &self,
            _browser: Option<&mut Browser>,
            _cursor: std::os::raw::c_ulong,
            type_: CursorType,
            _custom_cursor_info: Option<&CursorInfo>,
        ) -> i32 {
            let next = pointer::cursor_kind(type_);
            let mut current = self.state.cursor.lock().unwrap();
            if *current != next {
                *current = next;
                drop(current);
                self.state.report(Update::Cursor(next), &[]);
            }
            1
        }
    }
}

wrap_render_handler! {
    struct View { state: Arc<Bridge> }
    impl RenderHandler {
        fn accessibility_handler(&self) -> Option<AccessibilityHandler> {
            Some(self.state.a11y.handler())
        }
        fn root_screen_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) -> i32 {
            let Some(rect) = rect else { return 0 };
            *rect = self.state.screen_rect();
            1
        }
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = self.state.view_rect();
            }
        }
        fn screen_point(
            &self,
            _browser: Option<&mut Browser>,
            view_x: i32,
            view_y: i32,
            screen_x: Option<&mut i32>,
            screen_y: Option<&mut i32>,
        ) -> i32 {
            let (sx, sy) = self.state.layout().view_to_screen_pixels(view_x, view_y);
            if let Some(x) = screen_x {
                *x = sx;
            }
            if let Some(y) = screen_y {
                *y = sy;
            }
            1
        }
        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> i32 {
            let Some(info) = info else { return 0 };
            let layout = self.state.layout();
            let screen = self.state.screen_rect();
            info.device_scale_factor = layout.scale;
            info.depth = 24;
            info.depth_per_component = 8;
            info.is_monochrome = 0;
            info.rect = screen.clone();
            info.available_rect = screen;
            1
        }
        fn on_popup_show(&self, _browser: Option<&mut Browser>, show: i32) {
            let mut popup = self.state.popup.lock().unwrap();
            if show != 0 {
                popup.id = popup.id.saturating_add(1);
                popup.visible = true;
                let id = popup.id;
                let pending = popup.pending_rect.take();
                popup.rect = pending;
                drop(popup);
                #[cfg(target_os = "linux")]
                if let Some(accel) = &self.state.accelerated {
                    accel.lock().unwrap().on_popup_show(true);
                }
                self.state.report(Update::PopupShow { popup_id: id, visible: true }, &[]);
                if let Some(rect) = pending {
                    self.state.report(Update::PopupRect { popup_id: id, rect }, &[]);
                }
            } else {
                let id = popup.id;
                popup.visible = false;
                popup.rect = None;
                popup.pending_rect = None;
                drop(popup);
                #[cfg(target_os = "linux")]
                if let Some(accel) = &self.state.accelerated {
                    accel.lock().unwrap().on_popup_show(false);
                }
                self.state.report(Update::PopupShow { popup_id: id, visible: false }, &[]);
            }
        }
        fn on_popup_size(&self, _browser: Option<&mut Browser>, rect: Option<&Rect>) {
            let Some(rect) = rect else { return };
            let logical = LogicalRect::new(rect.x, rect.y, rect.width, rect.height);
            if logical.is_empty() {
                return;
            }
            let mut popup = self.state.popup.lock().unwrap();
            if popup.visible {
                let id = popup.id;
                popup.rect = Some(logical);
                drop(popup);
                #[cfg(target_os = "linux")]
                if let Some(accel) = &self.state.accelerated {
                    accel.lock().unwrap().on_popup_size();
                }
                self.state.report(Update::PopupRect { popup_id: id, rect: logical }, &[]);
            } else {
                popup.pending_rect = Some(logical);
            }
        }
        fn on_paint(&self, _browser: Option<&mut Browser>, kind: PaintElementType,
            _dirty: Option<&[Rect]>, buffer: *const u8, width: i32, height: i32) {
            if buffer.is_null()
                || width <= 0
                || height <= 0
                || self.state.document() == 0
            {
                return;
            }
            if kind == PaintElementType::POPUP {
                let (popup_id, rect) = {
                    let popup = self.state.popup.lock().unwrap();
                    if !popup.visible { return; }
                    let Some(rect) = popup.rect else { return };
                    (popup.id, rect)
                };
                let (width, height) = (width as u32, height as u32);
                let expected = omasium::expected_pixels(rect.width, rect.height, self.state.layout().scale);
                if (width, height) != (rect.width as u32, rect.height as u32) &&
                    (width.abs_diff(expected.0) > 1 || height.abs_diff(expected.1) > 1) { return; }
                let Ok(size) = pixel_bytes(width, height) else { return; };
                // SAFETY: CEF owns the callback's BGRA buffer until on_paint returns.
                let bytes = unsafe { std::slice::from_raw_parts(buffer, size) };
                self.state.report(Update::PopupPaint { popup_id, rect, width, height }, bytes);
                return;
            }
            // Never mask incomplete GPU acceleration with software CPU pixels.
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.accelerated {
                if kind == PaintElementType::VIEW {
                    accel.lock().unwrap().on_unexpected_software_paint();
                }
                return;
            }
            if kind != PaintElementType::VIEW { return; }
            let (width, height) = (width as u32, height as u32);
            let Some((layout, scale_mode, first_fallback)) =
                self.state.state.lock().unwrap().accept_paint(width, height, Instant::now())
            else {
                return;
            };
            let Ok(size) = pixel_bytes(width, height) else {
                self.state.report(Update::Failed("Window exceeds software frame limit".into()), &[]);
                return;
            };
            // SAFETY: CEF owns the width * height BGRA buffer until OnPaint returns.
            let bytes = unsafe { std::slice::from_raw_parts(buffer, size) };
            if is_incomplete_bgra(bytes, width, height) {
                return;
            }
            if first_fallback {
                eprintln!(
                    "omasium-cef: scale fallback rev {} · requested {}× ({}×{}), painted {}×{}",
                    layout.revision,
                    layout.scale,
                    layout.expected_width,
                    layout.expected_height,
                    width,
                    height
                );
            }
            self.state.state.lock().unwrap().painted_revision = layout.revision;
            self.state.report(
                Update::Paint {
                    layout_revision: layout.revision,
                    logical_width: layout.logical_width,
                    logical_height: layout.logical_height,
                    scale: layout.scale,
                    scale_mode,
                    width,
                    height,
                },
                bytes,
            );

        }
        fn start_dragging(
            &self,
            _browser: Option<&mut Browser>,
            _drag_data: Option<&mut DragData>,
            _allowed_ops: DragOperationsMask,
            _x: i32,
            _y: i32,
        ) -> i32 {
            // Abort native OS drag cleanly; cross-window drag-and-drop is Phase 2.6.
            0
        }
        fn on_accelerated_paint(
            &self,
            browser: Option<&mut Browser>,
            kind: PaintElementType,
            _dirty: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.accelerated {
                let layout = self.state.layout();
                let doc = self.state.document();
                let popup_snapshot = if kind == PaintElementType::POPUP {
                    let popup = self.state.popup.lock().unwrap();
                    popup.visible.then_some(popup.rect).flatten().map(|r| (popup.id, r))
                } else {
                    None
                };
                let retry_oom = accel
                    .lock()
                    .unwrap()
                    .on_accelerated_paint(kind, info, layout, doc, popup_snapshot);
                if retry_oom && let Some(browser) = browser {
                    let mut task = OomRetryInvalidate::new(browser.identifier());
                    let _ = post_delayed_task(ThreadId::UI, Some(&mut task), 60);
                }
            }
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
    struct OomRetryInvalidate { id: i32 }
    impl Task {
        fn execute(&self) {
            if let Some(browser) = browser_host_get_browser_by_identifier(self.id)
                && let Some(host) = browser.host()
            {
                host.invalidate(PaintElementType::VIEW);
            }
        }
    }
}

wrap_task! {
    struct ScaleFallbackCheck { id: i32, state: Arc<Bridge>, revision: u64 }
    impl Task {
        fn execute(&self) {
            let needs_refresh = {
                let st = self.state.state.lock().unwrap();
                st.layout.revision == self.revision
                    && st.painted_revision < self.revision
                    && st.awaiting_exact_since.is_some()
            };
            if needs_refresh
                && let Some(browser) = browser_host_get_browser_by_identifier(self.id)
                && let Some(host) = browser.host()
            {
                host.invalidate(PaintElementType::VIEW);
            }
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
                Some(Control::Resize(next)) => {
                    let Some(prev) = self.state.state.lock().unwrap().apply_resize(*next) else {
                        return;
                    };
                    #[cfg(target_os = "linux")]
                    if let Some(accel) = &self.state.accelerated {
                        accel.lock().unwrap().on_resize(GeometryRevision(next.revision));
                    }
                    let scale_changed = next.scale_changed_from(&prev);
                    let view_changed = next.view_changed_from(&prev);
                    let origin_changed = next.origin_changed_from(&prev);
                    if scale_changed || origin_changed {
                        host.notify_screen_info_changed();
                    }
                    if view_changed && !(scale_changed || origin_changed) {
                        host.was_resized();
                    }
                    if !view_changed || scale_changed {
                        host.invalidate(PaintElementType::VIEW);
                    }
                    self.state.schedule_fallback_check(self.id, *next);
                }
                Some(Control::SetFrameRate(fps)) => {
                    host.set_windowless_frame_rate((*fps).clamp(1, MAX_FRAME_RATE) as i32);
                }
                Some(Control::SetZoom(level)) => {
                    let level = if level.is_finite() {
                        level.clamp(-8.0, 9.0)
                    } else {
                        0.0
                    };
                    self.state.state.lock().unwrap().zoom_level = level;
                    host.set_zoom_level(level);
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
                Some(Control::DismissPopup) => host.notify_move_or_resize_started(),
                Some(Control::CancelCapture) => host.send_capture_lost_event(),
                Some(Control::Input {
                    document,
                    layout_revision,
                    input,
                }) => {
                    if *document != self.state.document() {
                        return;
                    }
                    if matches!(input, Input::Pointer { .. } | Input::Drag(_))
                        && *layout_revision != self.state.layout().revision
                    {
                        return;
                    }
                    input::dispatch_input(&browser, &host, input, &self.state.ime,
                        |update| self.state.report(update, &[]));
                }
                Some(Control::SetAccessibility(enabled)) => {
                    self.state.a11y.set_enabled(&host, *enabled);
                }
                Some(Control::A11yAction(request)) => {
                    self.state.a11y.dispatch_action(&host, request.clone());
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
wrap_task! {
    struct DispatchFrameControl { id: i32, state: Arc<Bridge>, message: ConsumerMessage }
    impl Task {
        fn execute(&self) {
            let browser = browser_host_get_browser_by_identifier(self.id);
            if let Some(accel) = &self.state.accelerated {
                accel
                    .lock()
                    .unwrap()
                    .handle_consumer_message(self.message.clone(), browser.as_ref());
            }
        }
    }
}

pub fn run() -> Result<()> {
    ensure!(pages::register(), "could not register local pages");
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let (route, layout): (Route, PageLayout) = receive(&socket)?;
    let a11y_socket = socket.try_clone()?;
    let a11y = A11yBridge::new(Arc::new(move |document, kind| {
        let event = Event { document, kind };
        if send(&a11y_socket, &event).is_err() {
            let _ = a11y_socket.shutdown(Shutdown::Both);
        }
    }));
    #[cfg(target_os = "linux")]
    let (accelerated_bridge, frame_reader, shared_texture_enabled) =
        match accelerated::AcceleratedBridge::try_init_from_env()? {
            Some(init) => {
                let enabled = init.producer.shared_texture_enabled();
                (Some(Mutex::new(init.producer)), init.reader, enabled)
            }
            None => (None, None, false),
        };
    #[cfg(not(target_os = "linux"))]
    let shared_texture_enabled = false;
    let state = Arc::new(Bridge {
        socket,
        state: Mutex::new(LayoutState::new(layout)),
        popup: Mutex::new(PopupState::default()),
        cursor: Mutex::new(CursorKind::Default),
        document: AtomicU64::new(0),
        ime: Mutex::new(input::ImeTracker::default()),
        #[cfg(target_os = "linux")]
        accelerated: accelerated_bridge,
        a11y,
    });
    let initial_fps = std::env::var(FRAME_RATE_ENV)
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(DEFAULT_FRAME_RATE)
        .clamp(1, MAX_FRAME_RATE);
    let mut client = LiveClient::new(state.clone());
    let mut window_info = WindowInfo::default().set_as_windowless(0);
    window_info.shared_texture_enabled = i32::from(shared_texture_enabled);
    let browser = browser_host_create_browser_sync(
        Some(&window_info),
        Some(&mut client),
        Some(&route.url().into()),
        Some(&BrowserSettings {
            windowless_frame_rate: initial_fps as i32,
            ..Default::default()
        }),
        None,
        None,
    )
    .context("could not create windowless browser")?;
    let id = browser.identifier();
    let host = browser.host().context("missing browser host")?;
    let _cdp_observer = state.a11y.attach_observer(&host);
    host.notify_screen_info_changed();
    host.set_focus(1);
    state.schedule_fallback_check(id, layout);
    #[cfg(target_os = "linux")]
    let frame_input = frame_reader.map(|channel| {
        let frame_state = state.clone();
        thread::Builder::new()
            .name("omasium-frame-rx".into())
            .spawn(move || {
                while let Ok(message) = channel.recv_consumer() {
                    let mut task = DispatchFrameControl::new(id, frame_state.clone(), message);
                    if post_task(ThreadId::UI, Some(&mut task)) == 0 {
                        break;
                    }
                }
            })
            .expect("spawn frame consumer reader thread")
    });
    let reader = state.clone();
    let input_stream = state.socket.try_clone()?;
    let input = thread::spawn(move || {
        let mut buffered = BufReader::new(input_stream);
        loop {
            let command = receive(&mut buffered).ok();
            let closing = command.is_none();
            let mut task = Dispatch::new(id, reader.clone(), command);
            if post_task(ThreadId::UI, Some(&mut task)) == 0 || closing {
                break;
            }
        }
    });
    run_message_loop();
    let _ = state.socket.shutdown(Shutdown::Both);
    #[cfg(target_os = "linux")]
    if let Some(accel) = &state.accelerated {
        accel.lock().unwrap().shutdown();
    }
    let _ = input.join();
    #[cfg(target_os = "linux")]
    if let Some(handle) = frame_input {
        let _ = handle.join();
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_transition_drops_stale_logical_frames_then_allows_fallback() {
        let r1 = PageLayout::from_view(1, 800, 600, 1.0);
        let r2 = PageLayout::from_view(2, 800, 600, 2.0);
        let mut st = LayoutState::new(r1);
        let t0 = Instant::now();
        assert_eq!(
            st.accept_paint(800, 600, t0).map(|(_, m, _)| m),
            Some(ScaleMode::Exact)
        );
        assert!(st.apply_resize(r2).is_some());
        // Retired revision is ignored.
        assert!(st.apply_resize(r1).is_none());
        // Stale 1× frame right after moving to 2× is dropped during grace window.
        assert!(
            st.accept_paint(800, 600, t0 + Duration::from_millis(20))
                .is_none()
        );
        // Exact 2× frame is accepted immediately.
        assert_eq!(
            st.accept_paint(1600, 1200, t0 + Duration::from_millis(40))
                .map(|(_, m, fb)| (m, fb)),
            Some((ScaleMode::Exact, false))
        );

        // If scale negotiation genuinely fails on a subsequent transition, the
        // logical frame is accepted after the grace window with fallback flagged.
        let r3 = PageLayout::from_view(3, 800, 600, 1.25);
        assert!(st.apply_resize(r3).is_some());
        let after_grace = st.awaiting_exact_since.unwrap() + SCALE_FALLBACK_GRACE;
        assert_eq!(
            st.accept_paint(800, 600, after_grace)
                .map(|(_, m, fb)| (m, fb)),
            Some((ScaleMode::FallbackLogical, true))
        );
        // Subsequent fallback frames do not repeat the first-fallback log flag.
        assert_eq!(
            st.accept_paint(800, 600, after_grace + Duration::from_millis(50))
                .map(|(_, m, fb)| (m, fb)),
            Some((ScaleMode::FallbackLogical, false))
        );
    }
}
