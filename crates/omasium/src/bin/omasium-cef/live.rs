//! Windowless CEF live host.
//!
//! Supports both:
//! - Legacy single-tab `--live` mode (when `OMASIUM_MULTI_TAB` is unset) for
//!   Phase 1/2 tests (`tests/gpu_accelerated_live.rs`).
//! - Multi-tab shared-helper `--live` mode (when `OMASIUM_MULTI_TAB=1`), hosting
//!   multiple windowless `CefBrowser` tabs inside one `omasium-cef` process with
//!   Phase 3 E4 mandatory immediate GPU slot pool retirement on `WasHidden(true)`.

#[path = "cdp_bridge.rs"]
mod cdp_bridge;
#[path = "downloads_media.rs"]
mod downloads_media;
#[path = "../../shell/host_protocol.rs"]
mod host_protocol;
#[path = "reader_bridge.rs"]
mod reader_bridge;
#[path = "shield_handler.rs"]
mod shield_handler;
#[path = "styler.rs"]
mod styler;
#[path = "webauthn_bridge.rs"]
mod webauthn_bridge;

use std::collections::HashMap;
use std::io::{self, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::AsFd;
#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use cef::*;
#[cfg(target_os = "linux")]
use omasium::FRAME_SOCKET_FD_ENV;
#[cfg(target_os = "linux")]
use omasium::frame_channel::FrameChannel;
#[cfg(target_os = "linux")]
use omasium::frame_protocol::{
    ConsumerCapabilities, DeviceIdentity, DocumentId, FramePublication, FrameSequence,
    ImageLayoutContract, MAX_SLOT_COUNT, POPUP_POOL_GEN_OFFSET, PixelFormat as WirePixelFormat,
    PoolAllocation, PoolGeneration, PoolRebuildReason, ProducerMessage, ProducerSync, SessionId,
    SinglePlaneLayout, SlotAllocationDescriptor, SlotIndex, SurfaceKind,
};
use omasium::frame_protocol::{ConsumerMessage, GeometryRevision};
use omasium::geometry::LogicalRect;
#[cfg(target_os = "linux")]
use omasium::gpu::{
    BorrowedDmaBufFrame, BorrowedDmaBufPlane, CropRect, GpuDeviceIdentity, GpuError,
    GpuFrameProducer, PixelFormat as GpuPixelFormat, VulkanContext,
};
use omasium::pointer::CursorKind;
use omasium::{
    Control, DEFAULT_FRAME_RATE, Event, FRAME_RATE_ENV, Input, MAX_FRAME_RATE, PageLayout, Route,
    ScaleMode, Update, is_incomplete_bgra, pixel_bytes, receive, send,
};

use host_protocol::{
    CEF_ROOT_CACHE_ENV, ContextMenuEditAction, ContextMenuRequest, EXTENDED_EVENTS_ENV,
    HelperExtensionEvent, HelperMessage, HostCommand, INITIAL_BG_RGB_ENV, INITIAL_DARK_MODE_ENV,
    MULTI_TAB_ENV,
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

// ============================================================================
// Entry point dispatcher
// ============================================================================

pub fn run() -> Result<()> {
    if std::env::var_os(MULTI_TAB_ENV).is_some() {
        run_multi_tab()
    } else {
        run_single_tab()
    }
}

// ============================================================================
// Legacy Single-Tab Mode (preserved intact for Phase 1/2 tests)
// ============================================================================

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
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: i32,
            _target_url: Option<&CefString>,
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
            // The one-view test harness has no UI for a second browser.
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
                Some(Control::StopLoad) => browser.stop_load(),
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

fn run_single_tab() -> Result<()> {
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

// ============================================================================
// Multi-Tab Shared-Helper Mode (`OMASIUM_MULTI_TAB=1`) with E4 GPU Retirement
// ============================================================================

fn write_helper_message(socket: &Mutex<UnixStream>, msg: &HelperMessage, pixels: &[u8]) {
    let stream = socket.lock().unwrap();
    if send(&*stream, msg)
        .and_then(|_| (&*stream).write_all(pixels))
        .is_err()
    {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

fn write_extension_event(
    socket: &Mutex<UnixStream>,
    enabled: &AtomicBool,
    event: &HelperExtensionEvent,
) {
    if !enabled.load(Ordering::Acquire) {
        return;
    }
    write_extension_event_force(socket, event);
}

fn write_extension_event_force(socket: &Mutex<UnixStream>, event: &HelperExtensionEvent) {
    let stream = socket.lock().unwrap();
    if send(&*stream, event).is_err() {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

/// Cooldown applied when repeated Vulkan OOM errors persist after purging idle
/// views and stepping down to 2 slots so a memory spike never permanently bricks a tab.
const GPU_OOM_COOLDOWN: Duration = Duration::from_millis(500);
const GPU_OOM_QUICK_RETRY_MS: i64 = 80;
const GPU_OOM_IMMEDIATE_RETRY_LIMIT: u32 = 3;

/// Pure, unit-testable per-view Vulkan OOM recovery state machine.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OomRecoveryState {
    consecutive_oom_paints: u32,
    slot_count_override: Option<usize>,
    paused_until: Option<Instant>,
    total_oom_recoveries: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OomRecoveryDecision {
    /// Background views purged & active pool stepped down to `slot_count`; retry soon.
    RetrySoon { delay_ms: i64, slot_count: usize },
    /// Sustained OOM pressure: pause paints for cooldown instead of failing closed permanently.
    CooldownPause { delay_ms: i64, slot_count: usize },
}

impl OomRecoveryState {
    fn effective_slot_count(&self, default_slots: usize) -> usize {
        self.slot_count_override
            .unwrap_or(default_slots)
            .clamp(1, default_slots.max(1))
    }

    fn can_attempt_paint(&self, now: Instant) -> bool {
        self.paused_until.is_none_or(|until| now >= until)
    }

    fn on_oom(&mut self, now: Instant, default_slots: usize) -> OomRecoveryDecision {
        self.consecutive_oom_paints = self.consecutive_oom_paints.saturating_add(1);
        self.total_oom_recoveries = self.total_oom_recoveries.saturating_add(1);
        let stepped = default_slots.clamp(1, 2);
        self.slot_count_override = Some(stepped);
        if self.consecutive_oom_paints <= GPU_OOM_IMMEDIATE_RETRY_LIMIT {
            self.paused_until = None;
            OomRecoveryDecision::RetrySoon {
                delay_ms: GPU_OOM_QUICK_RETRY_MS,
                slot_count: stepped,
            }
        } else {
            self.paused_until = Some(now + GPU_OOM_COOLDOWN);
            OomRecoveryDecision::CooldownPause {
                delay_ms: GPU_OOM_COOLDOWN.as_millis() as i64,
                slot_count: stepped,
            }
        }
    }

    /// Clear any active OOM pause on resize, tab reveal, or navigation reload.
    fn on_recovery_trigger(&mut self) {
        self.consecutive_oom_paints = 0;
        self.paused_until = None;
    }

    fn on_paint_success(&mut self) {
        self.consecutive_oom_paints = 0;
        self.paused_until = None;
    }
}

#[cfg(target_os = "linux")]
struct ViewAccelState {
    session: SessionId,
    producer: Option<GpuFrameProducer>,
    /// Cumulative base added to `producer.pool_generation()` so wire
    /// `PoolGeneration` remains strictly monotonic across E4 hide/retire/reveal.
    pool_gen_base: u64,
    popup_pool_gen_base: u64,
    active_geometry: GeometryRevision,
    committed_document: u64,
    document_loaded: bool,
    invalidated_on_load: bool,
    commit_min_capture_counter: Option<u64>,
    last_capture_counter: Option<u64>,
    exported_pool_generation: Option<u64>,
    exported_pool_geometry: Option<GeometryRevision>,
    force_pool_rebuild: bool,
    exported_popup_pool_generation: Option<u64>,
    exported_popup_id: Option<u64>,
    force_popup_pool_rebuild: bool,
    hidden: bool,
    accelerated_paints: u64,
    skipped_sequence: u64,
    oom: OomRecoveryState,
}

#[cfg(target_os = "linux")]
impl ViewAccelState {
    fn new(view_id: u64, geometry: GeometryRevision, initially_hidden: bool) -> Self {
        Self {
            session: SessionId(view_id),
            producer: None,
            pool_gen_base: 0,
            popup_pool_gen_base: 0,
            active_geometry: geometry,
            committed_document: 0,
            document_loaded: false,
            invalidated_on_load: false,
            commit_min_capture_counter: None,
            last_capture_counter: None,
            exported_pool_generation: None,
            exported_pool_geometry: None,
            force_pool_rebuild: true,
            exported_popup_pool_generation: None,
            exported_popup_id: None,
            force_popup_pool_rebuild: false,
            hidden: initially_hidden,
            accelerated_paints: 0,
            skipped_sequence: 0,
            oom: OomRecoveryState::default(),
        }
    }

    fn clear_popup_pool(&mut self, channel: &FrameChannel, channel_closed: bool) {
        if let Some(wire_gen) = self.exported_popup_pool_generation.take() {
            let local = wire_gen.saturating_sub(POPUP_POOL_GEN_OFFSET);
            self.popup_pool_gen_base = self.popup_pool_gen_base.max(local);
            if !channel_closed {
                let _ = channel.send_producer_nonblocking(ProducerMessage::PoolDestroy {
                    session: self.session,
                    pool: PoolGeneration(wire_gen),
                });
            }
        }
        self.exported_popup_id = None;
        self.force_popup_pool_rebuild = false;
        if let Some(producer) = self.producer.as_mut() {
            producer.release_all_popup_slots();
        }
    }

    /// Phase 3 E4 mandatory immediate pool retirement when a tab is hidden or closed:
    /// emits `PoolDestroy`, advances monotonic generation bases, destroys all
    /// owned Vulkan slot images/memory, and drops `GpuFrameProducer`.
    fn retire_pool_immediately(&mut self, channel: &FrameChannel, channel_closed: bool) {
        self.clear_popup_pool(channel, channel_closed);
        let base_before = self.pool_gen_base;
        let mut next_base = base_before;
        if let Some(wire_gen) = self.exported_pool_generation.take() {
            next_base = next_base.max(wire_gen);
            if !channel_closed {
                let _ = channel.send_producer_nonblocking(ProducerMessage::PoolDestroy {
                    session: self.session,
                    pool: PoolGeneration(wire_gen),
                });
            }
        }
        self.exported_pool_geometry = None;
        self.force_pool_rebuild = true;
        if let Some(mut prod) = self.producer.take() {
            next_base = next_base.max(base_before.saturating_add(prod.pool_generation()));
            prod.release_all_slots();
            drop(prod);
        }
        self.pool_gen_base = next_base;
    }
}

#[cfg(target_os = "linux")]
struct MultiTabAccel {
    channel: FrameChannel,
    expected_uuid: Option<[u8; 16]>,
    common_mods: Vec<u64>,
    slot_count: usize,
    shared_texture_enabled: bool,
    failed_closed: Option<(String, Vec<String>)>,
    channel_closed: bool,
    views: HashMap<u64, ViewAccelState>,
    // Keep `shared_vulkan` LAST so every view's `GpuFrameProducer` drops its
    // Vulkan images/command pools before the shared `VkDevice` is destroyed.
    shared_vulkan: Option<Arc<VulkanContext>>,
}

#[cfg(target_os = "linux")]
struct MultiTabAccelInit {
    accel: Arc<Mutex<MultiTabAccel>>,
    frame_reader: Option<FrameChannel>,
    shared_texture_enabled: bool,
}

#[cfg(target_os = "linux")]
impl MultiTabAccel {
    fn try_init_from_env() -> Result<Option<MultiTabAccelInit>> {
        let Some(raw) = std::env::var_os(FRAME_SOCKET_FD_ENV) else {
            return Ok(None);
        };
        let fd: RawFd = raw
            .to_string_lossy()
            .parse()
            .context("invalid OMASIUM_FRAME_SOCKET_FD")?;
        ensure!(fd > 2, "invalid inherited frame socket fd {fd}");
        // SAFETY: GPUI passed this newly duplicated, inheritable `SOCK_SEQPACKET`
        // descriptor solely to this helper process.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        let channel = FrameChannel::from_owned_fd(owned);

        let mut host = Self {
            channel,
            expected_uuid: None,
            common_mods: Vec::new(),
            slot_count: 3,
            shared_texture_enabled: false,
            failed_closed: None,
            channel_closed: false,
            views: HashMap::new(),
            shared_vulkan: None,
        };

        match recv_initial_capabilities_multi(&host.channel, Duration::from_secs(2)) {
            Ok(caps) => host.configure_for_capabilities(&caps),
            Err(reason) => {
                host.failed_closed = Some((
                    reason,
                    vec!["Initial ConsumerCapabilities handshake failed".into()],
                ));
            }
        }

        if host.failed_closed.is_none()
            && let Some(reason) = chromium_gpu_disabled_reason_multi()
        {
            host.shared_texture_enabled = false;
            host.failed_closed = Some((reason.clone(), vec![reason]));
        }

        let enabled = host.shared_texture_enabled && host.failed_closed.is_none();
        let reader = if enabled {
            Some(
                host.channel
                    .try_clone()
                    .context("failed to clone multi-tab frame channel")?,
            )
        } else {
            None
        };
        Ok(Some(MultiTabAccelInit {
            accel: Arc::new(Mutex::new(host)),
            frame_reader: reader,
            shared_texture_enabled: enabled,
        }))
    }

    fn configure_for_capabilities(&mut self, caps: &ConsumerCapabilities) {
        if !caps.supports_dmabuf_import() {
            let reason = caps
                .unavailable_reason()
                .unwrap_or_else(|| "GPUI consumer does not support DMA-BUF import".into());
            self.shared_texture_enabled = false;
            self.failed_closed = Some((reason, caps.missing_guarantees.clone()));
            return;
        }
        let slot_count = (caps.max_slots as usize).clamp(1, MAX_SLOT_COUNT);
        let expected_uuid = caps.device_identity.map(|d| d.device_uuid);
        let shared_ctx = match VulkanContext::new_hardware(expected_uuid) {
            Ok(ctx) => {
                if let Some(expected) = expected_uuid
                    && ctx.identity().device_uuid != expected
                {
                    let err = GpuError::DeviceMismatch {
                        expected_uuid: expected,
                        actual_uuid: ctx.identity().device_uuid,
                    };
                    let mut missing = caps.missing_guarantees.clone();
                    missing.push(err.to_string());
                    self.shared_texture_enabled = false;
                    self.failed_closed = Some((
                        format!("Hardware Vulkan GPU producer unavailable: {err}"),
                        missing,
                    ));
                    return;
                }
                Arc::new(ctx)
            }
            Err(err) => {
                let mut missing = caps.missing_guarantees.clone();
                missing.push(err.to_string());
                self.shared_texture_enabled = false;
                self.failed_closed = Some((
                    format!("Hardware Vulkan GPU producer unavailable: {err}"),
                    missing,
                ));
                return;
            }
        };
        let consumer_mods: Vec<u64> = caps
            .supported_bgra8_modifiers
            .iter()
            .filter(|m| m.plane_count == 1 && m.sampled_importable)
            .map(|m| m.modifier)
            .collect();
        let common_mods: Vec<u64> = shared_ctx
            .query_single_plane_modifiers()
            .into_iter()
            .filter(|m| m.export_and_import_owned && consumer_mods.contains(&m.modifier))
            .map(|m| m.modifier)
            .collect();

        if common_mods.is_empty() {
            let mut missing = caps.missing_guarantees.clone();
            missing.push("No common single-plane BGRA8888 DRM format modifier".into());
            self.shared_texture_enabled = false;
            self.failed_closed = Some((
                "Producer and GPUI consumer share no compatible single-plane BGRA8888 DRM modifier"
                    .into(),
                missing,
            ));
            return;
        }

        self.slot_count = slot_count;
        self.expected_uuid = expected_uuid;
        self.common_mods = common_mods;
        self.shared_vulkan = Some(shared_ctx);
        self.shared_texture_enabled = true;
        self.failed_closed = None;
    }

    fn register_view(&mut self, view_id: u64, revision: GeometryRevision, initially_hidden: bool) {
        self.views.insert(
            view_id,
            ViewAccelState::new(view_id, revision, initially_hidden),
        );
        if let Some((reason, missing)) = &self.failed_closed
            && !self.channel_closed
        {
            let _ =
                self.channel
                    .send_producer_nonblocking(ProducerMessage::AcceleratedUnavailable {
                        session: SessionId(view_id),
                        reason: reason.clone(),
                        missing_guarantees: missing.clone(),
                    });
        }
    }

    fn remove_view(&mut self, view_id: u64) {
        if let Some(mut v) = self.views.remove(&view_id) {
            v.retire_pool_immediately(&self.channel, self.channel_closed);
        }
    }

    fn on_view_hidden(&mut self, view_id: u64, hidden: bool) -> bool {
        let Some(v) = self.views.get_mut(&view_id) else {
            return false;
        };
        if v.hidden == hidden {
            return false;
        }
        if hidden {
            v.hidden = true;
            // E4 mandatory immediate GPU slot pool retirement on hide.
            v.retire_pool_immediately(&self.channel, self.channel_closed);
        } else {
            v.hidden = false;
            v.force_pool_rebuild = true;
            v.oom.on_recovery_trigger();
        }
        true
    }

    fn on_document_committed(&mut self, view_id: u64, document: u64, is_local: bool) {
        let channel_closed = self.channel_closed;
        if let Some(v) = self.views.get_mut(&view_id) {
            v.committed_document = document;
            v.document_loaded = !is_local;
            v.invalidated_on_load = false;
            v.commit_min_capture_counter = v.last_capture_counter;
            v.oom.on_recovery_trigger();
            v.clear_popup_pool(&self.channel, channel_closed);
        }
    }

    fn on_document_loaded(&mut self, view_id: u64, document: u64, browser: Option<&Browser>) {
        if !self.shared_texture_enabled || self.failed_closed.is_some() {
            return;
        }
        let Some(v) = self.views.get_mut(&view_id) else {
            return;
        };
        if document == 0 || document != v.committed_document || v.invalidated_on_load {
            return;
        }
        let was_gated = !v.document_loaded;
        v.document_loaded = true;
        v.invalidated_on_load = true;
        if !v.hidden
            && let Some(host) = browser.and_then(|b| b.host())
        {
            if was_gated {
                v.commit_min_capture_counter = v.last_capture_counter;
            }
            host.invalidate(PaintElementType::VIEW);
        }
    }

    fn on_resize(&mut self, view_id: u64, revision: GeometryRevision) {
        let channel_closed = self.channel_closed;
        if let Some(v) = self.views.get_mut(&view_id) {
            v.active_geometry = revision;
            v.force_pool_rebuild = true;
            v.oom.on_recovery_trigger();
            if let Some(wire_gen) = v.exported_pool_generation.take() {
                // Keep `pool_gen_base` stable while `v.producer` survives so late
                // `SlotReleased` messages for the just-retired generation still pass
                // `pool.0 > v.pool_gen_base` and free their 28+ MiB Vulkan images.
                // (`pool_gen_base` advances only in `retire_pool_immediately` when the
                // producer itself is dropped and replaced.)
                if !channel_closed {
                    let _ = self
                        .channel
                        .send_producer_nonblocking(ProducerMessage::PoolDestroy {
                            session: v.session,
                            pool: PoolGeneration(wire_gen),
                        });
                }
            }
            v.exported_pool_geometry = None;
            if let Some(producer) = v.producer.as_mut() {
                producer.retire_idle_slots();
            }
        }
    }

    fn on_popup_show(&mut self, view_id: u64, visible: bool) {
        let channel_closed = self.channel_closed;
        if let Some(v) = self.views.get_mut(&view_id) {
            if visible {
                v.force_popup_pool_rebuild = true;
            } else {
                v.clear_popup_pool(&self.channel, channel_closed);
            }
        }
    }

    fn on_popup_size(&mut self, view_id: u64) {
        if let Some(v) = self.views.get_mut(&view_id) {
            v.force_popup_pool_rebuild = true;
        }
    }

    fn on_unexpected_software_paint(&mut self, view_id: u64) {
        if self.failed_closed.is_some() || !self.shared_texture_enabled {
            return;
        }
        let Some(v) = self.views.get(&view_id) else {
            return;
        };
        if v.accelerated_paints > 0 || v.hidden {
            return;
        }
        let reason =
            "Chromium fell back to software OnPaint instead of OnAcceleratedPaint".to_owned();
        let missing =
            vec!["CEF shared_texture_enabled=1 did not deliver OnAcceleratedPaint".into()];
        self.fail_view_closed(view_id, reason, missing);
    }

    fn fail_view_closed(&mut self, view_id: u64, reason: String, missing: Vec<String>) {
        if let Some(v) = self.views.get_mut(&view_id) {
            v.retire_pool_immediately(&self.channel, self.channel_closed);
        }
        if !self.channel_closed {
            let _ =
                self.channel
                    .send_producer_nonblocking(ProducerMessage::AcceleratedUnavailable {
                        session: SessionId(view_id),
                        reason,
                        missing_guarantees: missing,
                    });
        }
    }

    /// Drop and retire Vulkan slot pools on every view other than `active_view_id`
    /// so idle/background views immediately return device memory during OOM spikes.
    fn purge_other_view_producers(&mut self, active_view_id: u64) -> usize {
        let channel_closed = self.channel_closed;
        let mut purged = 0usize;
        for (&vid, v) in &mut self.views {
            if vid != active_view_id
                && (v.producer.is_some() || v.exported_pool_generation.is_some())
            {
                v.retire_pool_immediately(&self.channel, channel_closed);
                purged += 1;
            }
        }
        purged
    }

    /// Recover from transient Vulkan `VK_ERROR_OUT_OF_DEVICE_MEMORY (-2)` /
    /// `VK_ERROR_OUT_OF_HOST_MEMORY (-1)` without permanently bricking the tab:
    /// purge non-active views, retire/recreate the active producer at 2 slots with
    /// strictly monotonic `pool_gen_base`, emit `ProducerCongested`, and schedule retry/cooldown.
    fn handle_view_oom(&mut self, view_id: u64, document: u64, code: i32) -> Option<i64> {
        let purged = self.purge_other_view_producers(view_id);
        let channel_closed = self.channel_closed;
        let default_slots = self.slot_count;
        let v = self.views.get_mut(&view_id)?;
        v.retire_pool_immediately(&self.channel, channel_closed);
        v.skipped_sequence = v.skipped_sequence.saturating_add(1);
        let decision = v.oom.on_oom(Instant::now(), default_slots);
        let (delay_ms, next_slots, paused) = match decision {
            OomRecoveryDecision::RetrySoon {
                delay_ms,
                slot_count,
            } => (delay_ms, slot_count, false),
            OomRecoveryDecision::CooldownPause {
                delay_ms,
                slot_count,
            } => (delay_ms, slot_count, true),
        };
        eprintln!(
            "omasium-cef: view {view_id} Vulkan OOM VkResult({code}) · purged {purged} idle view(s), stepped down to {next_slots} slots, {} ({delay_ms} ms)",
            if paused { "cooling down" } else { "retrying" }
        );
        if !channel_closed {
            let wire_gen = v.pool_gen_base;
            let _ = self
                .channel
                .send_producer_nonblocking(ProducerMessage::ProducerCongested {
                    session: v.session,
                    document: DocumentId(document),
                    geometry: v.active_geometry,
                    surface: SurfaceKind::MainPage,
                    pool: PoolGeneration(wire_gen),
                    skipped_sequence: FrameSequence(v.skipped_sequence),
                });
        }
        Some(delay_ms)
    }

    fn ensure_view_producer(
        &mut self,
        view_id: u64,
        coded_width: u32,
        coded_height: u32,
    ) -> std::result::Result<(), GpuError> {
        let default_slots = self.slot_count;
        let expected_uuid = self.expected_uuid;
        let common_mods = self.common_mods.clone();
        let needs_producer = self
            .views
            .get(&view_id)
            .ok_or_else(|| GpuError::InvalidLayout("unknown view".into()))?
            .producer
            .is_none();
        let shared_ctx = if needs_producer {
            if let Some(ctx) = &self.shared_vulkan {
                Some(Arc::clone(ctx))
            } else {
                let ctx = Arc::new(VulkanContext::new_hardware(expected_uuid)?);
                if let Some(expected) = expected_uuid
                    && ctx.identity().device_uuid != expected
                {
                    return Err(GpuError::DeviceMismatch {
                        expected_uuid: expected,
                        actual_uuid: ctx.identity().device_uuid,
                    });
                }
                self.shared_vulkan = Some(Arc::clone(&ctx));
                Some(ctx)
            }
        } else {
            None
        };
        let Some(v) = self.views.get_mut(&view_id) else {
            return Err(GpuError::InvalidLayout("unknown view".into()));
        };
        let target_slots = {
            let base = v.oom.effective_slot_count(default_slots);
            let pixels = u64::from(coded_width).saturating_mul(u64::from(coded_height));
            // On 2x Retina / 4K+ surfaces (>= 3.5M physical pixels), cap initial Vulkan DMA-BUF
            // pools at 2 slots so memory-tight Vulkan drivers (e.g. Asahi honeykrisp) avoid OOM.
            if pixels >= 3_500_000 {
                base.min(2)
            } else {
                base
            }
        };
        if let Some(ctx) = shared_ctx {
            let mut prod = GpuFrameProducer::new_with_shared_context(target_slots, ctx)?;
            prod.set_allowed_modifiers(common_mods);
            v.producer = Some(prod);
            v.force_pool_rebuild = true;
        }
        Ok(())
    }

    fn on_accelerated_paint(
        &mut self,
        view_id: u64,
        kind: PaintElementType,
        info: Option<&AcceleratedPaintInfo>,
        layout: PageLayout,
        document: u64,
        popup: Option<(u64, LogicalRect)>,
    ) -> Option<i64> {
        if !self.shared_texture_enabled || self.failed_closed.is_some() || self.channel_closed {
            return None;
        }
        if kind == PaintElementType::POPUP {
            self.on_accelerated_popup_paint(view_id, info, layout, document, popup);
            return None;
        }
        if kind != PaintElementType::VIEW {
            return None;
        }
        let now = Instant::now();
        let v = self.views.get_mut(&view_id)?;
        if v.hidden || !v.oom.can_attempt_paint(now) {
            return None;
        }
        if let Some(info) = info
            && info.extra.has_capture_counter != 0
        {
            v.last_capture_counter = Some(info.extra.capture_counter);
        }
        if document == 0 || document != v.committed_document || !v.document_loaded {
            return None;
        }
        let Some(info) = info else {
            self.fail_view_closed(
                view_id,
                "OnAcceleratedPaint delivered null AcceleratedPaintInfo".into(),
                vec!["Null AcceleratedPaintInfo from CEF".into()],
            );
            return None;
        };
        if info.extra.has_capture_counter != 0 {
            let counter = info.extra.capture_counter;
            if let Some(min_counter) = v.commit_min_capture_counter {
                if counter == min_counter {
                    return None;
                }
                v.commit_min_capture_counter = None;
            }
        }
        v.accelerated_paints = v.accelerated_paints.saturating_add(1);
        if info.format != ColorType::BGRA_8888 {
            self.fail_view_closed(
                view_id,
                format!(
                    "Unsupported CEF accelerated color format ({})",
                    info.format.get_raw()
                ),
                vec!["Only single-plane BGRA_8888 accelerated frames are supported".into()],
            );
            return None;
        }
        let coded_width = info.extra.coded_size.width.max(0) as u32;
        let coded_height = info.extra.coded_size.height.max(0) as u32;
        let visible_rect =
            if info.extra.visible_rect.width > 0 && info.extra.visible_rect.height > 0 {
                CropRect {
                    x: info.extra.visible_rect.x.max(0) as u32,
                    y: info.extra.visible_rect.y.max(0) as u32,
                    width: info.extra.visible_rect.width as u32,
                    height: info.extra.visible_rect.height as u32,
                }
            } else {
                CropRect::full(coded_width, coded_height)
            };
        if !extent_matches_layout_multi(visible_rect.width, visible_rect.height, layout) {
            return None;
        }
        let borrowed = borrowed_frame_from_cef_multi(info, coded_width, coded_height, visible_rect);

        if let Err(err) = self.ensure_view_producer(view_id, coded_width, coded_height) {
            if let GpuError::Vulkan { code, .. } = err
                && (code == -2 || code == -1)
            {
                return self.handle_view_oom(view_id, document, code);
            }
            let msg = format!("Failed creating GPU producer on reveal: {err}");
            self.fail_view_closed(view_id, msg.clone(), vec![msg]);
            return None;
        }

        let copy_result = {
            let v = self.views.get_mut(&view_id)?;
            let producer = v.producer.as_mut()?;
            if v.force_pool_rebuild || v.exported_pool_geometry != Some(v.active_geometry) {
                producer.force_reallocate_pool();
                v.force_pool_rebuild = false;
            }
            producer.copy_from_borrowed(&borrowed)
        };

        let published = match copy_result {
            Ok(frame) => {
                if let Some(v) = self.views.get_mut(&view_id) {
                    v.oom.on_paint_success();
                }
                frame
            }
            Err(GpuError::PoolExhausted) => {
                if let Some(v) = self.views.get_mut(&view_id)
                    && let Some(producer) = v.producer.as_ref()
                {
                    let wire_gen = v.pool_gen_base.saturating_add(producer.pool_generation());
                    v.skipped_sequence = v.skipped_sequence.saturating_add(1);
                    if wire_gen > 0 {
                        let _ = self.channel.send_producer_nonblocking(
                            ProducerMessage::ProducerCongested {
                                session: v.session,
                                document: DocumentId(document),
                                geometry: v.active_geometry,
                                surface: SurfaceKind::MainPage,
                                pool: PoolGeneration(wire_gen),
                                skipped_sequence: FrameSequence(v.skipped_sequence),
                            },
                        );
                    }
                }
                return None;
            }
            Err(GpuError::Vulkan { code, .. }) if code == -2 || code == -1 => {
                return self.handle_view_oom(view_id, document, code);
            }
            Err(err) => {
                let msg = format!("GPU producer failed closed inside OnAcceleratedPaint: {err}");
                self.fail_view_closed(view_id, msg, vec![err.to_string()]);
                return None;
            }
        };

        let v = self.views.get_mut(&view_id)?;
        let producer = v.producer.as_mut()?;

        let wire_pool_gen = v.pool_gen_base.saturating_add(published.pool_generation);
        if v.exported_pool_generation != Some(wire_pool_gen)
            || v.exported_pool_geometry != Some(v.active_geometry)
        {
            let alloc = match build_pool_allocation_multi(
                producer,
                v.session,
                v.active_geometry,
                SurfaceKind::MainPage,
                wire_pool_gen,
            ) {
                Ok(a) => a,
                Err(err) => {
                    self.fail_view_closed(
                        view_id,
                        format!("Failed to export owned GPU slot pool: {err}"),
                        vec![err.to_string()],
                    );
                    return None;
                }
            };
            match self
                .channel
                .send_producer_nonblocking(ProducerMessage::PoolAllocate(alloc))
            {
                Ok(()) => {
                    v.exported_pool_generation = Some(wire_pool_gen);
                    v.exported_pool_geometry = Some(v.active_geometry);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return None,
                Err(_) => {
                    self.channel_closed = true;
                    return None;
                }
            }
        }

        let (seq, _) =
            match producer.mark_slot_in_use(published.pool_generation, published.slot_index) {
                Ok(res) => res,
                Err(err) => {
                    self.fail_view_closed(
                        view_id,
                        format!("Failed transitioning owned GPU slot to InUse: {err}"),
                        vec![err.to_string()],
                    );
                    return None;
                }
            };

        let frame_msg = ProducerMessage::FrameReady(FramePublication {
            session: v.session,
            document: DocumentId(document),
            geometry: v.active_geometry,
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(wire_pool_gen),
            slot: SlotIndex(published.slot_index as u32),
            sequence: FrameSequence(seq),
            width: published.layout.width,
            height: published.layout.height,
            sync: ProducerSync::ProducerCompleted,
        });
        if let Err(err) = self.channel.send_producer_nonblocking(frame_msg) {
            let _ = producer.release_slot(published.pool_generation, published.slot_index);
            if err.kind() != io::ErrorKind::WouldBlock {
                self.channel_closed = true;
            }
        }
        None
    }

    fn on_accelerated_popup_paint(
        &mut self,
        view_id: u64,
        info: Option<&AcceleratedPaintInfo>,
        layout: PageLayout,
        document: u64,
        popup: Option<(u64, LogicalRect)>,
    ) {
        let Some((popup_id, rect)) = popup else {
            return;
        };
        let Some(info) = info else { return };
        if info.format != ColorType::BGRA_8888 || document == 0 {
            return;
        }
        let Some(v) = self.views.get_mut(&view_id) else {
            return;
        };
        if v.hidden || document != v.committed_document {
            return;
        }
        let coded_width = info.extra.coded_size.width.max(0) as u32;
        let coded_height = info.extra.coded_size.height.max(0) as u32;
        let visible_rect =
            if info.extra.visible_rect.width > 0 && info.extra.visible_rect.height > 0 {
                CropRect {
                    x: info.extra.visible_rect.x.max(0) as u32,
                    y: info.extra.visible_rect.y.max(0) as u32,
                    width: info.extra.visible_rect.width as u32,
                    height: info.extra.visible_rect.height as u32,
                }
            } else {
                CropRect::full(coded_width, coded_height)
            };
        let expected = omasium::expected_pixels(rect.width, rect.height, layout.scale);
        let matches_logical =
            (visible_rect.width, visible_rect.height) == (rect.width as u32, rect.height as u32);
        let matches_scaled = visible_rect.width.abs_diff(expected.0) <= 1
            && visible_rect.height.abs_diff(expected.1) <= 1;
        if !matches_logical && !matches_scaled {
            return;
        }
        let borrowed = borrowed_frame_from_cef_multi(info, coded_width, coded_height, visible_rect);
        let Some(producer) = v.producer.as_mut() else {
            return;
        };
        if v.force_popup_pool_rebuild || v.exported_popup_id != Some(popup_id) {
            producer.force_reallocate_popup_pool();
            v.force_popup_pool_rebuild = false;
        }
        let Ok(published) = producer.copy_popup_from_borrowed(&borrowed) else {
            return;
        };
        let local_gen = published
            .pool_generation
            .saturating_sub(POPUP_POOL_GEN_OFFSET);
        let wire_pool_gen = POPUP_POOL_GEN_OFFSET
            .saturating_add(v.popup_pool_gen_base)
            .saturating_add(local_gen);
        let popup_geom = GeometryRevision(popup_id);
        if v.exported_popup_pool_generation != Some(wire_pool_gen)
            || v.exported_popup_id != Some(popup_id)
        {
            let Ok(alloc) =
                build_popup_pool_allocation_multi(producer, v.session, popup_geom, wire_pool_gen)
            else {
                return;
            };
            match self
                .channel
                .send_producer_nonblocking(ProducerMessage::PoolAllocate(alloc))
            {
                Ok(()) => {
                    v.exported_popup_pool_generation = Some(wire_pool_gen);
                    v.exported_popup_id = Some(popup_id);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.channel_closed = true;
                    return;
                }
            }
        }
        let Ok((seq, _)) =
            producer.mark_popup_slot_in_use(published.pool_generation, published.slot_index)
        else {
            return;
        };
        let frame_msg = ProducerMessage::FrameReady(FramePublication {
            session: v.session,
            document: DocumentId(document),
            geometry: popup_geom,
            surface: SurfaceKind::Popup,
            pool: PoolGeneration(wire_pool_gen),
            slot: SlotIndex(published.slot_index as u32),
            sequence: FrameSequence(seq),
            width: published.layout.width,
            height: published.layout.height,
            sync: ProducerSync::ProducerCompleted,
        });
        if let Err(err) = self.channel.send_producer_nonblocking(frame_msg) {
            let _ = producer.release_popup_slot(published.pool_generation, published.slot_index);
            if err.kind() != io::ErrorKind::WouldBlock {
                self.channel_closed = true;
            }
        }
    }

    fn handle_consumer_message(
        &mut self,
        message: ConsumerMessage,
        registry: &Mutex<MultiTabRegistry>,
    ) {
        match message {
            ConsumerMessage::SlotReleased {
                session,
                pool,
                slot,
                ..
            } => {
                let Some(v) = self.views.get_mut(&session.0) else {
                    return;
                };
                if let Some(producer) = v.producer.as_mut() {
                    if pool.0 > POPUP_POOL_GEN_OFFSET {
                        let local = pool.0.saturating_sub(POPUP_POOL_GEN_OFFSET);
                        if local > v.popup_pool_gen_base {
                            let prod_gen = POPUP_POOL_GEN_OFFSET + (local - v.popup_pool_gen_base);
                            let _ = producer.release_popup_slot(prod_gen, slot.0 as usize);
                        }
                    } else if pool.0 > v.pool_gen_base {
                        let prod_gen = pool.0 - v.pool_gen_base;
                        let _ = producer.release_slot(prod_gen, slot.0 as usize);
                    }
                }
            }
            ConsumerMessage::RequestFreshFrame {
                session,
                geometry,
                surface,
                ..
            } => {
                let browser_id = registry
                    .lock()
                    .unwrap()
                    .views
                    .get(&session.0)
                    .map(|e| e.browser_id);
                let browser = browser_id.and_then(browser_host_get_browser_by_identifier);
                let Some(v) = self.views.get_mut(&session.0) else {
                    return;
                };
                if surface == SurfaceKind::Popup {
                    if self.shared_texture_enabled
                        && !v.hidden
                        && let Some(host) = browser.as_ref().and_then(|b| b.host())
                    {
                        host.invalidate(PaintElementType::POPUP);
                    }
                    return;
                }
                if geometry > v.active_geometry {
                    v.active_geometry = geometry;
                    v.force_pool_rebuild = true;
                }
                v.oom.on_recovery_trigger();
                if self.shared_texture_enabled
                    && !v.hidden
                    && let Some(host) = browser.as_ref().and_then(|b| b.host())
                {
                    host.invalidate(PaintElementType::VIEW);
                }
            }
            ConsumerMessage::RequestPoolRebuild {
                session,
                geometry,
                surface,
                reason,
            } => {
                let browser_id = registry
                    .lock()
                    .unwrap()
                    .views
                    .get(&session.0)
                    .map(|e| e.browser_id);
                let browser = browser_id.and_then(browser_host_get_browser_by_identifier);
                let channel_closed = self.channel_closed;
                let Some(v) = self.views.get_mut(&session.0) else {
                    return;
                };
                if surface == SurfaceKind::Popup {
                    v.clear_popup_pool(&self.channel, channel_closed);
                    v.force_popup_pool_rebuild = true;
                    if self.shared_texture_enabled
                        && !v.hidden
                        && let Some(host) = browser.as_ref().and_then(|b| b.host())
                    {
                        host.invalidate(PaintElementType::POPUP);
                    }
                    return;
                }
                if geometry > v.active_geometry {
                    v.active_geometry = geometry;
                }
                if reason == PoolRebuildReason::DeviceLost {
                    // Drop all view producers before releasing the shared VkDevice so
                    // recovery allocates cleanly on a fresh hardware device.
                    for other in self.views.values_mut() {
                        other.retire_pool_immediately(&self.channel, channel_closed);
                    }
                    self.shared_vulkan = None;
                } else if reason == PoolRebuildReason::ImportFailed {
                    v.retire_pool_immediately(&self.channel, channel_closed);
                }
                if let Some(v) = self.views.get_mut(&session.0) {
                    v.force_pool_rebuild = true;
                    if self.shared_texture_enabled
                        && !v.hidden
                        && let Some(host) = browser.as_ref().and_then(|b| b.host())
                    {
                        host.invalidate(PaintElementType::VIEW);
                    }
                }
            }
            ConsumerMessage::SetThrottled { session, throttled } => {
                if !self.on_view_hidden(session.0, throttled) {
                    return;
                }
                let browser_id = registry
                    .lock()
                    .unwrap()
                    .views
                    .get(&session.0)
                    .map(|e| e.browser_id);
                let browser = browser_id.and_then(browser_host_get_browser_by_identifier);
                if let Some(host) = browser.as_ref().and_then(|b| b.host()) {
                    host.was_hidden(i32::from(throttled));
                    if !throttled && self.shared_texture_enabled {
                        host.invalidate(PaintElementType::VIEW);
                    }
                }
            }
            ConsumerMessage::Capabilities(caps) => {
                let channel_closed = self.channel_closed;
                for v in self.views.values_mut() {
                    v.retire_pool_immediately(&self.channel, channel_closed);
                }
                self.configure_for_capabilities(&caps);
                let visible_ids: Vec<i32> = {
                    let reg = registry.lock().unwrap();
                    self.views
                        .iter()
                        .filter(|(_, v)| !v.hidden)
                        .filter_map(|(vid, _)| reg.views.get(vid).map(|e| e.browser_id))
                        .collect()
                };
                if self.shared_texture_enabled {
                    for bid in visible_ids {
                        if let Some(browser) = browser_host_get_browser_by_identifier(bid)
                            && let Some(host) = browser.host()
                        {
                            host.invalidate(PaintElementType::VIEW);
                        }
                    }
                }
            }
        }
    }

    fn shutdown(&mut self) {
        let ids: Vec<u64> = self.views.keys().copied().collect();
        for id in ids {
            if let Some(mut v) = self.views.remove(&id) {
                v.retire_pool_immediately(&self.channel, self.channel_closed);
            }
        }
        self.channel_closed = true;
        self.channel.shutdown();
    }
}

#[cfg(target_os = "linux")]
fn chromium_gpu_disabled_reason_multi() -> Option<String> {
    let mut headless = false;
    let mut disable_gpu = false;
    for arg in std::env::args() {
        if arg == "--disable-gpu" {
            disable_gpu = true;
        } else if arg == "--ozone-platform=headless" {
            headless = true;
        }
    }
    if disable_gpu || headless {
        Some(
            "CEF helper is running without hardware Wayland GPU acceleration (--ozone-platform=headless / --disable-gpu)"
                .into(),
        )
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn recv_initial_capabilities_multi(
    channel: &FrameChannel,
    timeout: Duration,
) -> std::result::Result<ConsumerCapabilities, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Timed out waiting for GPUI ConsumerCapabilities handshake".into());
        }
        let mut pfd = libc::pollfd {
            fd: channel.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: `pfd` points to one valid `libc::pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll on frame channel failed: {err}"));
        }
        if rc == 0 {
            return Err("Timed out waiting for GPUI ConsumerCapabilities handshake".into());
        }
        match channel.recv_consumer() {
            Ok(ConsumerMessage::Capabilities(caps)) => return Ok(caps),
            Ok(other) => {
                return Err(format!(
                    "Unexpected message before ConsumerCapabilities handshake: {other:?}"
                ));
            }
            Err(err) => return Err(format!("Failed reading ConsumerCapabilities: {err}")),
        }
    }
}

#[cfg(target_os = "linux")]
fn extent_matches_layout_multi(width: u32, height: u32, layout: PageLayout) -> bool {
    layout.classify_paint(width, height).is_some()
        || (width.abs_diff(layout.expected_width) <= 1
            && height.abs_diff(layout.expected_height) <= 1)
}

#[cfg(target_os = "linux")]
fn borrowed_frame_from_cef_multi(
    info: &AcceleratedPaintInfo,
    coded_width: u32,
    coded_height: u32,
    visible_rect: CropRect,
) -> BorrowedDmaBufFrame {
    let mut extra_planes = [None; 3];
    let n = info.plane_count.clamp(0, info.planes.len() as i32) as usize;
    for idx in 1..n.min(4) {
        let p = &info.planes[idx];
        extra_planes[idx - 1] = Some(BorrowedDmaBufPlane {
            fd: p.fd,
            offset: p.offset,
            stride: p.stride,
            size: p.size,
        });
    }
    BorrowedDmaBufFrame {
        format: GpuPixelFormat::Bgra8888,
        coded_width,
        coded_height,
        visible_rect,
        modifier: info.modifier,
        plane_count: info.plane_count,
        plane: BorrowedDmaBufPlane {
            fd: info.planes[0].fd,
            offset: info.planes[0].offset,
            stride: info.planes[0].stride,
            size: info.planes[0].size,
        },
        extra_planes,
    }
}

#[cfg(target_os = "linux")]
fn to_wire_device_identity_multi(id: &GpuDeviceIdentity) -> DeviceIdentity {
    DeviceIdentity {
        vendor_id: id.vendor_id,
        device_id: id.device_id,
        device_uuid: id.device_uuid,
        driver_uuid: id.driver_uuid,
    }
}

#[cfg(target_os = "linux")]
fn build_pool_allocation_multi(
    producer: &GpuFrameProducer,
    session: SessionId,
    geometry: GeometryRevision,
    surface: SurfaceKind,
    wire_pool_gen: u64,
) -> std::result::Result<PoolAllocation, GpuError> {
    let (_, exported) = producer.export_active_pool()?;
    let device = to_wire_device_identity_multi(producer.device_identity());
    let slots = exported
        .into_iter()
        .map(|(desc, fd)| SlotAllocationDescriptor {
            slot: SlotIndex(desc.slot_index as u32),
            plane: SinglePlaneLayout {
                width: desc.layout.width,
                height: desc.layout.height,
                format: WirePixelFormat::Bgra8Unorm,
                drm_modifier: desc.layout.modifier,
                stride: desc.layout.stride,
                offset: desc.layout.offset,
                size_bytes: desc.layout.allocation_size,
                layout: ImageLayoutContract::General,
            },
            fd,
            extra_planes: Vec::new(),
        })
        .collect();
    Ok(PoolAllocation {
        session,
        geometry,
        surface,
        pool: PoolGeneration(wire_pool_gen),
        device: Some(device),
        slots,
    })
}

#[cfg(target_os = "linux")]
fn build_popup_pool_allocation_multi(
    producer: &GpuFrameProducer,
    session: SessionId,
    geometry: GeometryRevision,
    wire_pool_gen: u64,
) -> std::result::Result<PoolAllocation, GpuError> {
    let (_, exported) = producer.export_active_popup_pool()?;
    let device = to_wire_device_identity_multi(producer.device_identity());
    let slots = exported
        .into_iter()
        .map(|(desc, fd)| SlotAllocationDescriptor {
            slot: SlotIndex(desc.slot_index as u32),
            plane: SinglePlaneLayout {
                width: desc.layout.width,
                height: desc.layout.height,
                format: WirePixelFormat::Bgra8Unorm,
                drm_modifier: desc.layout.modifier,
                stride: desc.layout.stride,
                offset: desc.layout.offset,
                size_bytes: desc.layout.allocation_size,
                layout: ImageLayoutContract::General,
            },
            fd,
            extra_planes: Vec::new(),
        })
        .collect();
    Ok(PoolAllocation {
        session,
        geometry,
        surface: SurfaceKind::Popup,
        pool: PoolGeneration(wire_pool_gen),
        device: Some(device),
        slots,
    })
}

struct LiveViewEntry {
    browser_id: i32,
    bridge: Arc<MultiViewBridge>,
    _cdp_observer: Option<Registration>,
    _shield_cdp_observer: Option<Registration>,
    _media_cdp_observer: Option<Registration>,
    _webauthn_cdp_observer: Option<Registration>,
    _reader_cdp_observer: Option<Registration>,
    _automation_cdp_observer: Option<Registration>,
}

struct MultiTabRegistry {
    views: HashMap<u64, LiveViewEntry>,
    private_views: std::collections::BTreeSet<u64>,
    private_request_context: Option<RequestContext>,
    profile_request_contexts: HashMap<String, RequestContext>,
    pending_profiles: HashMap<String, HashMap<u64, Vec<HostCommand>>>,
    devtools_for_target: HashMap<u64, u64>,
    devtools_target_for_view: HashMap<u64, u64>,
    shutting_down: bool,
}

struct MultiTabContext {
    socket: Arc<Mutex<UnixStream>>,
    extended_events: Arc<AtomicBool>,
    shield: Arc<shield_handler::ShieldRuntime>,
    downloads_media: Arc<downloads_media::DownloadMediaRuntime>,
    webauthn: Arc<webauthn_bridge::WebAuthnRuntime>,
    reader: Arc<reader_bridge::ReaderBridgeRuntime>,
    cdp: Arc<cdp_bridge::AutomationCdpRuntime>,
    registry: Arc<Mutex<MultiTabRegistry>>,
    styles: Mutex<omasium::site_styles::Styles>,
    color_scheme: Mutex<(bool, u32)>,
    next_cdp_id: AtomicI32,
    root_cache_dir: Option<std::path::PathBuf>,
    pending_media_perms: Arc<Mutex<HashMap<u64, (u64, MediaAccessCallback)>>>,
    pending_browser_perms: Arc<Mutex<HashMap<u64, (u64, PermissionPromptCallback)>>>,
    pending_cooperative_close: Arc<Mutex<std::collections::BTreeSet<u64>>>,
    pending_before_unload: Arc<Mutex<HashMap<u64, JsdialogCallback>>>,
    next_perm_prompt_id: AtomicU64,
    #[cfg(target_os = "linux")]
    accel: Option<Arc<Mutex<MultiTabAccel>>>,
    shared_texture_enabled: bool,
}

impl MultiTabContext {
    fn new_bridge(
        self: &Arc<Self>,
        view_id: u64,
        layout: PageLayout,
        child: Option<BrowserChild>,
    ) -> Arc<MultiViewBridge> {
        let a11y_socket = Arc::clone(&self.socket);
        let a11y = A11yBridge::new(Arc::new(move |document, kind| {
            let msg = HelperMessage::ViewEvent {
                view_id,
                event: Event { document, kind },
            };
            write_helper_message(&a11y_socket, &msg, &[]);
        }));
        Arc::new(MultiViewBridge {
            view_id,
            devtools_target: None,
            child,
            ctx: Arc::clone(self),
            state: Mutex::new(LayoutState::new(layout)),
            popup: Mutex::new(PopupState::default()),
            cursor: Mutex::new(CursorKind::Default),
            document: AtomicU64::new(0),
            ime: Mutex::new(input::ImeTracker::default()),
            a11y,
            last_favicon_key: Mutex::new(None),
        })
    }

    fn register_browser(
        &self,
        bridge: Arc<MultiViewBridge>,
        browser: &Browser,
        url: &str,
        initially_hidden: bool,
        a11y_enabled: bool,
        is_private: bool,
    ) {
        let view_id = bridge.view_id;
        let (scheme_dark, scheme_bg_rgb) = *self.color_scheme.lock().unwrap();
        let bid = browser.identifier();
        let (
            cdp_observer,
            shield_cdp_observer,
            media_cdp_observer,
            webauthn_cdp_observer,
            reader_cdp_observer,
            automation_cdp_observer,
        ) = match browser.host() {
            Some(host) => {
                apply_color_scheme_cdp(&host, &self.next_cdp_id, scheme_dark, scheme_bg_rgb);
                let obs = bridge.a11y.attach_observer(&host);
                let shield_obs = self.shield.attach_cdp_observer(view_id, &host);
                let media_obs = self.downloads_media.attach_media_observer(view_id, &host);
                let webauthn_obs = self.webauthn.attach_observer(view_id, url, &host);
                let reader_obs = self.reader.attach_observer(view_id, &host);
                let automation_obs = self.cdp.attach_observer(view_id, &host);
                self.shield.register_view(view_id, url, Some(&host));
                if a11y_enabled {
                    bridge.a11y.set_enabled(&host, true);
                }
                host.notify_screen_info_changed();
                if initially_hidden {
                    host.was_hidden(1);
                    host.set_focus(0);
                } else {
                    host.set_focus(1);
                }
                (
                    obs,
                    shield_obs,
                    media_obs,
                    webauthn_obs,
                    reader_obs,
                    automation_obs,
                )
            }
            None => {
                self.shield.register_view(view_id, url, None);
                (None, None, None, None, None, None)
            }
        };
        bridge.schedule_fallback_check(bid, bridge.layout());
        {
            let mut reg = self.registry.lock().unwrap();
            reg.views.insert(
                view_id,
                LiveViewEntry {
                    browser_id: bid,
                    bridge,
                    _cdp_observer: cdp_observer,
                    _shield_cdp_observer: shield_cdp_observer,
                    _media_cdp_observer: media_cdp_observer,
                    _webauthn_cdp_observer: webauthn_cdp_observer,
                    _reader_cdp_observer: reader_cdp_observer,
                    _automation_cdp_observer: automation_cdp_observer,
                },
            );
            if is_private {
                reg.private_views.insert(view_id);
            }
        }
    }

    fn apply_styles(
        &self,
        vid: u64,
        frame: &Frame,
        url: &str,
        previous: &omasium::site_styles::Styles,
    ) {
        let private = self.downloads_media.is_view_private(vid);
        let script = omasium::site_styles::update_script(
            url,
            private,
            previous,
            &self.styles.lock().unwrap(),
        );
        if let Some(script) = script {
            frame.execute_java_script(
                Some(&script.as_str().into()),
                Some(&"omasium://site-styles".into()),
                0,
            );
        }
    }
}

fn sanitize_profile_storage_key(raw: &str) -> Option<String> {
    // Never collapse distinct named profiles by filtering or truncating IDs.
    (!raw.is_empty()
        && raw.len() <= 220
        && raw
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
    .then(|| raw.to_owned())
}

fn decode_media_permission_names(mask: u32) -> Vec<String> {
    let mut names = Vec::new();
    if (mask & MediaAccessPermissionTypes::DEVICE_VIDEO_CAPTURE.get_raw()) != 0 {
        names.push("camera".to_owned());
    }
    if (mask & MediaAccessPermissionTypes::DEVICE_AUDIO_CAPTURE.get_raw()) != 0 {
        names.push("microphone".to_owned());
    }
    if (mask
        & (MediaAccessPermissionTypes::DESKTOP_VIDEO_CAPTURE.get_raw()
            | MediaAccessPermissionTypes::DESKTOP_AUDIO_CAPTURE.get_raw()))
        != 0
    {
        names.push("screen_share".to_owned());
    }
    if names.is_empty() {
        names.push("media".to_owned());
    }
    names
}

fn decode_browser_permission_names(mask: u32) -> Vec<String> {
    let mut names = Vec::new();
    let checks: &[(PermissionRequestTypes, &str)] = &[
        (PermissionRequestTypes::CAMERA_STREAM, "camera"),
        (PermissionRequestTypes::CAMERA_PAN_TILT_ZOOM, "camera"),
        (PermissionRequestTypes::MIC_STREAM, "microphone"),
        (PermissionRequestTypes::GEOLOCATION, "geolocation"),
        (PermissionRequestTypes::NOTIFICATIONS, "notifications"),
        (PermissionRequestTypes::CLIPBOARD, "clipboard"),
        (PermissionRequestTypes::MIDI_SYSEX, "midi"),
        (PermissionRequestTypes::LOCAL_FONTS, "local_fonts"),
        (PermissionRequestTypes::IDLE_DETECTION, "idle_detection"),
        (PermissionRequestTypes::POINTER_LOCK, "pointer_lock"),
        (PermissionRequestTypes::KEYBOARD_LOCK, "keyboard_lock"),
        (
            PermissionRequestTypes::MULTIPLE_DOWNLOADS,
            "multiple_downloads",
        ),
    ];
    for (flag, slug) in checks {
        if (mask & flag.get_raw()) != 0 && !names.iter().any(|s| s == slug) {
            names.push((*slug).to_owned());
        }
    }
    if names.is_empty() {
        names.push("site_permission".to_owned());
    }
    names
}

fn apply_color_scheme_cdp(host: &BrowserHost, cdp_id: &AtomicI32, dark: bool, background_rgb: u32) {
    let media_id = cdp_id.fetch_add(1, Ordering::Relaxed);
    let media_payload = serde_json::json!({
        "id": media_id,
        "method": "Emulation.setEmulatedMedia",
        "params": {
            "features": [
                {
                    "name": "prefers-color-scheme",
                    "value": if dark { "dark" } else { "light" },
                }
            ]
        }
    });
    if let Ok(bytes) = serde_json::to_vec(&media_payload) {
        let _ = host.send_dev_tools_message(Some(&bytes));
    }

    let bg_id = cdp_id.fetch_add(1, Ordering::Relaxed);
    let r = (background_rgb >> 16) & 0xff;
    let g = (background_rgb >> 8) & 0xff;
    let b = background_rgb & 0xff;
    let bg_payload = serde_json::json!({
        "id": bg_id,
        "method": "Emulation.setDefaultBackgroundColorOverride",
        "params": {
            "color": { "r": r, "g": g, "b": b, "a": 1 }
        }
    });
    if let Ok(bytes) = serde_json::to_vec(&bg_payload) {
        let _ = host.send_dev_tools_message(Some(&bytes));
    }
}

fn non_empty_trimmed(raw: String, max_chars: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= max_chars {
        Some(trimmed.to_owned())
    } else {
        Some(trimmed.chars().take(max_chars).collect())
    }
}

fn extract_context_menu_request(
    view_id: u64,
    params: &ContextMenuParams,
    fallback_page_url: Option<String>,
) -> ContextMenuRequest {
    let link_url = non_empty_trimmed(CefString::from(&params.link_url()).to_string(), 4096)
        .or_else(|| {
            non_empty_trimmed(
                CefString::from(&params.unfiltered_link_url()).to_string(),
                4096,
            )
        });
    let src_url = non_empty_trimmed(CefString::from(&params.source_url()).to_string(), 4096);
    let page_url = non_empty_trimmed(CefString::from(&params.page_url()).to_string(), 4096)
        .or_else(|| non_empty_trimmed(CefString::from(&params.frame_url()).to_string(), 4096))
        .or(fallback_page_url)
        .unwrap_or_default();
    let selection_text =
        non_empty_trimmed(CefString::from(&params.selection_text()).to_string(), 4096);
    let edit_flags = sys::cef_context_menu_edit_state_flags_t::from(params.edit_state_flags()).0;
    let has_flag = |flag: sys::cef_context_menu_edit_state_flags_t| (edit_flags & flag.0) != 0;

    ContextMenuRequest {
        view_id,
        x: params.xcoord(),
        y: params.ycoord(),
        link_url,
        src_url,
        page_url,
        selection_text,
        is_editable: params.is_editable() != 0,
        can_undo: has_flag(sys::cef_context_menu_edit_state_flags_t::CM_EDITFLAG_CAN_UNDO),
        can_redo: has_flag(sys::cef_context_menu_edit_state_flags_t::CM_EDITFLAG_CAN_REDO),
        can_cut: has_flag(sys::cef_context_menu_edit_state_flags_t::CM_EDITFLAG_CAN_CUT),
        can_copy: has_flag(sys::cef_context_menu_edit_state_flags_t::CM_EDITFLAG_CAN_COPY),
        can_paste: has_flag(sys::cef_context_menu_edit_state_flags_t::CM_EDITFLAG_CAN_PASTE),
        can_select_all: has_flag(
            sys::cef_context_menu_edit_state_flags_t::CM_EDITFLAG_CAN_SELECT_ALL,
        ),
        is_image: params.media_type() == ContextMenuMediaType::IMAGE
            || params.has_image_contents() != 0,
    }
}

wrap_context_menu_handler! {
    struct MultiContextMenus { state: Arc<MultiViewBridge> }
    impl ContextMenuHandler {
        fn on_before_context_menu(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            model: Option<&mut MenuModel>,
        ) {
            if let Some(model) = model {
                model.clear();
            }
            if self.state.devtools_target.is_some() {
                return;
            }
            let Some(params) = params else { return };
            let fallback_url = browser
                .and_then(|b| b.main_frame())
                .and_then(|f| non_empty_trimmed(CefString::from(&f.url()).to_string(), 4096));
            let request = extract_context_menu_request(self.state.view_id, params, fallback_url);
            write_extension_event(
                &self.state.ctx.socket,
                &self.state.ctx.extended_events,
                &HelperExtensionEvent::ContextMenuRequested(request),
            );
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

struct BrowserChild {
    opener_view_id: u64,
    opener_document: u64,
    background: bool,
    target: String,
}

struct MultiViewBridge {
    child: Option<BrowserChild>,
    view_id: u64,
    devtools_target: Option<u64>,
    ctx: Arc<MultiTabContext>,
    state: Mutex<LayoutState>,
    popup: Mutex<PopupState>,
    cursor: Mutex<CursorKind>,
    document: AtomicU64,
    ime: Mutex<input::ImeTracker>,
    a11y: Arc<A11yBridge>,
    last_favicon_key: Mutex<Option<(String, String)>>,
}

impl MultiViewBridge {
    fn document(&self) -> u64 {
        self.document.load(Ordering::Relaxed)
    }

    fn layout(&self) -> PageLayout {
        self.state.lock().unwrap().layout
    }

    fn report(&self, kind: Update, pixels: &[u8]) {
        let msg = HelperMessage::ViewEvent {
            view_id: self.view_id,
            event: Event {
                document: self.document(),
                kind,
            },
        };
        write_helper_message(&self.ctx.socket, &msg, pixels);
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

    fn schedule_fallback_check(self: &Arc<Self>, browser_id: i32, layout: PageLayout) {
        if !layout.expects_scaled_pixels() {
            return;
        }
        let mut check = MultiScaleFallbackCheck::new(browser_id, self.clone(), layout.revision);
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

wrap_find_handler! {
    struct MultiFindHandler { state: Arc<MultiViewBridge> }
    impl FindHandler {
        fn on_find_result(
            &self,
            _browser: Option<&mut Browser>,
            identifier: i32,
            count: i32,
            _selection_rect: Option<&Rect>,
            active_match_ordinal: i32,
            final_update: i32,
        ) {
            write_extension_event(
                &self.state.ctx.socket,
                &self.state.ctx.extended_events,
                &HelperExtensionEvent::FindResultUpdated {
                    view_id: self.state.view_id,
                    identifier,
                    count,
                    active_match_ordinal,
                    final_update: final_update != 0,
                },
            );
        }
    }
}

wrap_permission_handler! {
    struct MultiPermissionHandler { state: Arc<MultiViewBridge> }
    impl PermissionHandler {
        fn on_request_media_access_permission(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            requesting_origin: Option<&CefString>,
            requested_permissions: u32,
            callback: Option<&mut MediaAccessCallback>,
        ) -> i32 {
            if self.state.devtools_target.is_some() {
                return 0;
            }
            let Some(callback) = callback else { return 0; };
            let origin = requesting_origin
                .map(ToString::to_string)
                .unwrap_or_default();
            let prompt_id = self
                .state
                .ctx
                .next_perm_prompt_id
                .fetch_add(1, Ordering::Relaxed);
            self.state
                .ctx
                .pending_media_perms
                .lock()
                .unwrap()
                .insert(prompt_id, (self.state.view_id, callback.clone()));
            write_extension_event(
                &self.state.ctx.socket,
                &self.state.ctx.extended_events,
                &HelperExtensionEvent::PermissionRequested {
                    prompt_id,
                    view_id: self.state.view_id,
                    origin,
                    permissions: decode_media_permission_names(requested_permissions),
                    is_media: true,
                    raw_mask: requested_permissions,
                },
            );
            1
        }
        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            prompt_id: u64,
            requesting_origin: Option<&CefString>,
            requested_permissions: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> i32 {
            if self.state.devtools_target.is_some() {
                return 0;
            }
            let Some(callback) = callback else { return 0; };
            let origin = requesting_origin
                .map(ToString::to_string)
                .unwrap_or_default();
            let effective_id = if prompt_id != 0 {
                prompt_id
            } else {
                self.state
                    .ctx
                    .next_perm_prompt_id
                    .fetch_add(1, Ordering::Relaxed)
            };
            self.state
                .ctx
                .pending_browser_perms
                .lock()
                .unwrap()
                .insert(effective_id, (self.state.view_id, callback.clone()));
            write_extension_event(
                &self.state.ctx.socket,
                &self.state.ctx.extended_events,
                &HelperExtensionEvent::PermissionRequested {
                    prompt_id: effective_id,
                    view_id: self.state.view_id,
                    origin,
                    permissions: decode_browser_permission_names(requested_permissions),
                    is_media: false,
                    raw_mask: requested_permissions,
                },
            );
            1
        }
        fn on_dismiss_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            prompt_id: u64,
            _result: PermissionRequestResult,
        ) {
            self.state
                .ctx
                .pending_browser_perms
                .lock()
                .unwrap()
                .remove(&prompt_id);
            write_extension_event(
                &self.state.ctx.socket,
                &self.state.ctx.extended_events,
                &HelperExtensionEvent::PermissionPromptDismissed {
                    prompt_id,
                    view_id: self.state.view_id,
                },
            );
        }
    }
}

wrap_pdf_print_callback! {
    struct MultiPdfPrintCallback {
        ctx: Arc<MultiTabContext>,
        view_id: u64,
        request_id: u64,
    }
    impl PdfPrintCallback {
        fn on_pdf_print_finished(&self, path: Option<&CefString>, ok: i32) {
            let path_str = path.map(ToString::to_string).unwrap_or_default();
            write_extension_event_force(
                &self.ctx.socket,
                &HelperExtensionEvent::PdfPrintFinished {
                    view_id: self.view_id,
                    request_id: self.request_id,
                    path: path_str,
                    ok: ok != 0,
                },
            );
        }
    }
}

wrap_life_span_handler! {
    struct MultiDevToolsLifetime {
        ctx: Arc<MultiTabContext>,
        target_view_id: u64,
        devtools_view_id: u64,
    }
    impl LifeSpanHandler {
        fn on_after_created(&self, _browser: Option<&mut Browser>) {
            {
                let mut reg = self.ctx.registry.lock().unwrap();
                reg.devtools_for_target
                    .insert(self.target_view_id, self.devtools_view_id);
                reg.devtools_target_for_view
                    .insert(self.devtools_view_id, self.target_view_id);
            }
            write_extension_event_force(
                &self.ctx.socket,
                &HelperExtensionEvent::DevToolsStateChanged {
                    target_view_id: self.target_view_id,
                    devtools_view_id: self.devtools_view_id,
                    open: true,
                },
            );
        }
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            {
                let mut reg = self.ctx.registry.lock().unwrap();
                if reg.devtools_for_target.get(&self.target_view_id) == Some(&self.devtools_view_id)
                {
                    reg.devtools_for_target.remove(&self.target_view_id);
                }
                reg.devtools_target_for_view.remove(&self.devtools_view_id);
            }
            write_extension_event_force(
                &self.ctx.socket,
                &HelperExtensionEvent::DevToolsStateChanged {
                    target_view_id: self.target_view_id,
                    devtools_view_id: self.devtools_view_id,
                    open: false,
                },
            );
        }
    }
}

wrap_client! {
    struct MultiDevToolsClient {
        ctx: Arc<MultiTabContext>,
        target_view_id: u64,
        devtools_view_id: u64,
    }
    impl Client {
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(MultiDevToolsLifetime::new(
                Arc::clone(&self.ctx),
                self.target_view_id,
                self.devtools_view_id,
            ))
        }
    }
}

wrap_jsdialog_handler! {
    struct MultiJsDialogs {
        state: Arc<MultiViewBridge>,
    }
    impl JsdialogHandler {
        fn on_before_unload_dialog(
            &self,
            _browser: Option<&mut Browser>,
            _message_text: Option<&CefString>,
            is_reload: i32,
            callback: Option<&mut JsdialogCallback>,
        ) -> i32 {
            let vid = self.state.view_id;
            let was_cooperative_close = self
                .state
                .ctx
                .pending_cooperative_close
                .lock()
                .unwrap()
                .remove(&vid);
            if was_cooperative_close {
                // Cooperative hibernation/RAM close MUST never silently discard an
                // unsaved draft (`docs/memory.md` §2.4): cancel immediately and notify
                // the shell so the tab is promoted to ActiveDraft protection.
                if let Some(cb) = callback {
                    cb.cont(0, None);
                }
                write_extension_event_force(
                    &self.state.ctx.socket,
                    &HelperExtensionEvent::BeforeUnloadCancelled { view_id: vid },
                );
                return 1;
            }
            if let Some(cb) = callback {
                self.state
                    .ctx
                    .pending_before_unload
                    .lock()
                    .unwrap()
                    .insert(vid, cb.clone());
                write_extension_event_force(
                    &self.state.ctx.socket,
                    &HelperExtensionEvent::BeforeUnloadRequested {
                        view_id: vid,
                        is_reload: is_reload != 0,
                    },
                );
                return 1;
            }
            0
        }
        fn on_reset_dialog_state(&self, _browser: Option<&mut Browser>) {
            let vid = self.state.view_id;
            self.state
                .ctx
                .pending_before_unload
                .lock()
                .unwrap()
                .remove(&vid);
            self.state
                .ctx
                .pending_cooperative_close
                .lock()
                .unwrap()
                .remove(&vid);
        }
    }
}

wrap_client! {
    struct MultiClient { state: Arc<MultiViewBridge> }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> { Some(MultiView::new(self.state.clone())) }
        fn display_handler(&self) -> Option<DisplayHandler> { Some(MultiDisplay::new(self.state.clone())) }
        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(self.state.ctx.downloads_media.download_handler(self.state.view_id))
        }
        fn find_handler(&self) -> Option<FindHandler> { Some(MultiFindHandler::new(self.state.clone())) }
        fn permission_handler(&self) -> Option<PermissionHandler> {
            Some(MultiPermissionHandler::new(self.state.clone()))
        }
        fn jsdialog_handler(&self) -> Option<JsdialogHandler> {
            Some(MultiJsDialogs::new(self.state.clone()))
        }
        fn load_handler(&self) -> Option<LoadHandler> { Some(MultiLoads::new(self.state.clone())) }
        fn request_handler(&self) -> Option<RequestHandler> { Some(MultiRequests::new(self.state.clone())) }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> { Some(MultiLifetime::new(self.state.clone())) }
        fn context_menu_handler(&self) -> Option<ContextMenuHandler> {
            Some(MultiContextMenus::new(self.state.clone()))
        }
    }
}

wrap_life_span_handler! {
    struct MultiLifetime { state: Arc<MultiViewBridge> }
    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: i32,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            disposition: WindowOpenDisposition,
            user_gesture: i32,
            _popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut i32>,
        ) -> i32 {
            // Keep Chromium's original navigation, opener rules and request context.
            // Replaying the URL in the opener destroys postMessage and POST handoffs.
            let (Some(info), Some(slot), Some(main)) =
                (window_info, client, browser.and_then(|b| b.main_frame())) else { return 1 };
            let current = CefString::from(&main.url()).to_string();
            let target = target_url.map(ToString::to_string).unwrap_or_default();
            if user_gesture != 0
                && self.state.ctx.extended_events.load(Ordering::Acquire)
                && self.state.devtools_target.is_none()
                && let Some(origin) = omasium::origin_from_http_url(&current)
                && let Some(scheme) = omasium::extract_external_protocol_scheme(&target)
            {
                write_extension_event(
                    &self.state.ctx.socket,
                    &self.state.ctx.extended_events,
                    &HelperExtensionEvent::ExternalProtocolRequested {
                        view_id: self.state.view_id,
                        origin,
                        scheme,
                        url: target,
                        user_gesture: true,
                    },
                );
                return 1;
            }
            if user_gesture == 0 || !self.state.ctx.extended_events.load(Ordering::Acquire)
                || self.state.devtools_target.is_some() || !omasium::is_valid_http_url(&current)
                || !(target.is_empty() || target == "about:blank" || omasium::is_valid_http_url(&target))
                || !matches!(disposition, WindowOpenDisposition::NEW_POPUP
                    | WindowOpenDisposition::NEW_FOREGROUND_TAB | WindowOpenDisposition::NEW_WINDOW
                    | WindowOpenDisposition::NEW_BACKGROUND_TAB)
            {
                return 1;
            }
            static NEXT_CHILD: AtomicU64 = AtomicU64::new(1);
            let transient = disposition == WindowOpenDisposition::NEW_POPUP
                || target.is_empty() || target == "about:blank";
            let base = if transient { host_protocol::POPUP_VIEW_BASE } else { host_protocol::CHILD_VIEW_BASE };
            let view_id = base + NEXT_CHILD.fetch_add(1, Ordering::Relaxed);
            let child = BrowserChild {
                opener_view_id: self.state.view_id,
                opener_document: self.state.document(),
                background: disposition == WindowOpenDisposition::NEW_BACKGROUND_TAB,
                target: if target.is_empty() { "about:blank".into() } else { target },
            };
            info.windowless_rendering_enabled = 1;
            info.parent_window = 0;
            info.runtime_style = RuntimeStyle::ALLOY;
            info.shared_texture_enabled = i32::from(self.state.ctx.shared_texture_enabled);
            *slot = Some(MultiClient::new(self.state.ctx.new_bridge(view_id, self.state.layout(), Some(child))));
            0
        }
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            if let Some(child) = &self.state.child {
                let Some(browser) = browser else { return };
                let ctx = &self.state.ctx;
                let view_id = self.state.view_id;
                let valid = {
                    let reg = ctx.registry.lock().unwrap();
                    !reg.shutting_down && reg.views.get(&child.opener_view_id)
                        .is_some_and(|parent| parent.bridge.document() == child.opener_document)
                };
                if !valid {
                    if let Some(host) = browser.host() { host.close_browser(1); }
                    return;
                }
                let private = ctx.downloads_media.is_view_private(child.opener_view_id);
                ctx.downloads_media.set_view_private(view_id, private);
                #[cfg(target_os = "linux")]
                if let Some(accel) = &ctx.accel {
                    accel.lock().unwrap().register_view(view_id, GeometryRevision(self.state.layout().revision), true);
                }
                // Route the child before registering observers that can send events.
                write_extension_event_force(&ctx.socket, &HelperExtensionEvent::BrowserChildCreated {
                    opener_view_id: child.opener_view_id,
                    opener_document: child.opener_document,
                    background: child.background,
                    view_id,
                    target: child.target.clone(),
                });
                ctx.register_browser(self.state.clone(), browser, &child.target, true, false, private);
                return;
            }
            let Some(target_view_id) = self.state.devtools_target else {
                return;
            };
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            let (scheme_dark, scheme_bg_rgb) = *self.state.ctx.color_scheme.lock().unwrap();
            if let Some(host) = browser.host() {
                apply_color_scheme_cdp(&host, &self.state.ctx.next_cdp_id, scheme_dark, scheme_bg_rgb);
                host.notify_screen_info_changed();
                host.was_hidden(0);
                host.set_focus(1);
                host.invalidate(PaintElementType::VIEW);
            }
            self.state.schedule_fallback_check(bid, self.state.layout());
            {
                let mut reg = self.state.ctx.registry.lock().unwrap();
                reg.views.insert(
                    self.state.view_id,
                    LiveViewEntry {
                        browser_id: bid,
                        bridge: Arc::clone(&self.state),
                        _cdp_observer: None,
                        _shield_cdp_observer: None,
                        _media_cdp_observer: None,
                        _webauthn_cdp_observer: None,
                        _reader_cdp_observer: None,
                        _automation_cdp_observer: None,
                    },
                );
                reg.devtools_for_target
                    .insert(target_view_id, self.state.view_id);
                reg.devtools_target_for_view
                    .insert(self.state.view_id, target_view_id);
            }
            write_helper_message(
                &self.state.ctx.socket,
                &HelperMessage::ViewCreated {
                    view_id: self.state.view_id,
                },
                &[],
            );
            write_extension_event_force(
                &self.state.ctx.socket,
                &HelperExtensionEvent::DevToolsStateChanged {
                    target_view_id,
                    devtools_view_id: self.state.view_id,
                    open: true,
                },
            );
        }
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            self.state.ctx.shield.unregister_view(self.state.view_id);
            self.state
                .ctx
                .downloads_media
                .unregister_view(self.state.view_id);
            self.state.ctx.webauthn.unregister_view(self.state.view_id);
            self.state
                .ctx
                .reader
                .fail_pending_for_view(self.state.view_id, "view closed");
            self.state
                .ctx
                .cdp
                .fail_pending_for_view(self.state.view_id, "view closed");
            self.state
                .ctx
                .pending_cooperative_close
                .lock()
                .unwrap()
                .remove(&self.state.view_id);
            self.state
                .ctx
                .pending_before_unload
                .lock()
                .unwrap()
                .remove(&self.state.view_id);
            // Cancel any pending permission callbacks owned by this view.
            {
                let mut media = self.state.ctx.pending_media_perms.lock().unwrap();
                let stale: Vec<u64> = media
                    .iter()
                    .filter_map(|(&id, (vid, _))| (*vid == self.state.view_id).then_some(id))
                    .collect();
                for id in stale {
                    if let Some((_, cb)) = media.remove(&id) {
                        cb.cancel();
                    }
                }
            }
            {
                let mut perms = self.state.ctx.pending_browser_perms.lock().unwrap();
                let stale: Vec<u64> = perms
                    .iter()
                    .filter_map(|(&id, (vid, _))| (*vid == self.state.view_id).then_some(id))
                    .collect();
                for id in stale {
                    if let Some((_, cb)) = perms.remove(&id) {
                        cb.cont(PermissionRequestResult::DISMISS);
                    }
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.ctx.accel {
                accel.lock().unwrap().remove_view(self.state.view_id);
            }
            let mut closed_devtools_pair: Option<(u64, u64)> = None;
            let should_quit = {
                let mut reg = self.state.ctx.registry.lock().unwrap();
                reg.views.remove(&self.state.view_id);
                reg.private_views.remove(&self.state.view_id);
                if let Some(target_vid) = reg.devtools_target_for_view.remove(&self.state.view_id) {
                    if reg.devtools_for_target.get(&target_vid) == Some(&self.state.view_id) {
                        reg.devtools_for_target.remove(&target_vid);
                    }
                    closed_devtools_pair = Some((target_vid, self.state.view_id));
                } else if let Some(dt_vid) = reg.devtools_for_target.remove(&self.state.view_id) {
                    reg.devtools_target_for_view.remove(&dt_vid);
                    closed_devtools_pair = Some((self.state.view_id, dt_vid));
                }
                if reg.private_views.is_empty() {
                    reg.private_request_context = None;
                }
                reg.shutting_down && reg.views.is_empty()
            };
            if let Some((target_view_id, devtools_view_id)) = closed_devtools_pair {
                write_extension_event_force(
                    &self.state.ctx.socket,
                    &HelperExtensionEvent::DevToolsStateChanged {
                        target_view_id,
                        devtools_view_id,
                        open: false,
                    },
                );
            }
            write_helper_message(
                &self.state.ctx.socket,
                &HelperMessage::ViewClosed {
                    view_id: self.state.view_id,
                },
                &[],
            );
            if should_quit {
                quit_message_loop();
            }
        }
    }
}

wrap_request_handler! {
    struct MultiRequests { state: Arc<MultiViewBridge> }
    impl RequestHandler {
        fn on_before_browse(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            user_gesture: i32,
            _redirect: i32,
        ) -> i32 {
            let Some(frame) = frame else { return 1; };
            let Some(request) = request else { return 1; };
            let url = CefString::from(&request.url()).to_string();
            if self.state.devtools_target.is_some() {
                let dt_allowed = url.starts_with("devtools://")
                    || url.starts_with("chrome-devtools://")
                    || url == "about:blank"
                    || url.starts_with("data:")
                    || url.starts_with("blob:");
                return i32::from(!dt_allowed);
            }
            let is_main = frame.is_main() != 0;
            let allowed = if is_main && self.state.child.is_some() {
                url == "about:blank" || omasium::is_valid_http_url(&url)
            } else if is_main {
                Route::resolve_navigable(&url).is_some()
            } else {
                matches!(Route::resolve_navigable(&url), Some(Route::Web(_)))
                    || url == "about:blank"
                    || url.starts_with("blob:https://")
                    || url.starts_with("blob:http://")
                    || url.starts_with("data:")
            };
            if !allowed {
                if self.state.ctx.extended_events.load(Ordering::Acquire)
                    && let Some(scheme) = omasium::extract_external_protocol_scheme(&url)
                {
                    let main_url = browser
                        .as_deref()
                        .and_then(|b| b.main_frame())
                        .map(|f| CefString::from(&f.url()).to_string())
                        .unwrap_or_default();
                    let frame_url = CefString::from(&frame.url()).to_string();
                    let referrer_url = CefString::from(&request.referrer_url()).to_string();
                    let child_target = self
                        .state
                        .child
                        .as_ref()
                        .map(|c| c.target.clone())
                        .unwrap_or_default();
                    let opener_url = self
                        .state
                        .child
                        .as_ref()
                        .and_then(|c| self.state.ctx.shield.current_url_for_view(c.opener_view_id))
                        .unwrap_or_default();
                    let origin = omasium::origin_from_http_url(&main_url)
                        .or_else(|| omasium::origin_from_http_url(&frame_url))
                        .or_else(|| omasium::origin_from_http_url(&referrer_url))
                        .or_else(|| omasium::origin_from_http_url(&child_target))
                        .or_else(|| omasium::origin_from_http_url(&opener_url));
                    if let Some(origin) = origin {
                        write_extension_event(
                            &self.state.ctx.socket,
                            &self.state.ctx.extended_events,
                            &HelperExtensionEvent::ExternalProtocolRequested {
                                view_id: self.state.view_id,
                                origin,
                                scheme,
                                url,
                                user_gesture: user_gesture != 0,
                            },
                        );
                    }
                }
                return 1;
            }
            if let Some(cleaned_url) = self.state.ctx.shield.handle_before_browse(
                self.state.view_id,
                browser.as_deref(),
                &url,
                is_main,
            ) {
                frame.load_url(Some(&cleaned_url.as_str().into()));
                return 1;
            }
            0
        }
        fn on_open_urlfrom_tab(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            user_gesture: i32,
        ) -> i32 {
            if user_gesture == 0
                || self.state.devtools_target.is_some()
                || !self.state.ctx.extended_events.load(Ordering::Acquire)
            {
                return 0;
            }
            let Some(target) = target_url.map(ToString::to_string) else {
                return 0;
            };
            let Some(scheme) = omasium::extract_external_protocol_scheme(&target) else {
                return 0;
            };
            let main_url = browser
                .as_deref()
                .and_then(|b| b.main_frame())
                .map(|f| CefString::from(&f.url()).to_string())
                .unwrap_or_default();
            let frame_url = frame
                .as_deref()
                .map(|f| CefString::from(&f.url()).to_string())
                .unwrap_or_default();
            let Some(origin) = omasium::origin_from_http_url(&main_url)
                .or_else(|| omasium::origin_from_http_url(&frame_url))
            else {
                return 1;
            };
            write_extension_event(
                &self.state.ctx.socket,
                &self.state.ctx.extended_events,
                &HelperExtensionEvent::ExternalProtocolRequested {
                    view_id: self.state.view_id,
                    origin,
                    scheme,
                    url: target,
                    user_gesture: true,
                },
            );
            1
        }
        fn resource_request_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            is_navigation: i32,
            is_download: i32,
            request_initiator: Option<&CefString>,
            _disable_default_handling: Option<&mut i32>,
        ) -> Option<ResourceRequestHandler> {
            if is_download != 0 || self.state.devtools_target.is_some() {
                return None;
            }
            let request = request?;
            let req_url = CefString::from(&request.url()).to_string();
            let is_main_doc =
                is_navigation != 0 && request.resource_type() == ResourceType::MAIN_FRAME;
            let source_url = if is_main_doc {
                req_url.clone()
            } else {
                self.state
                    .ctx
                    .shield
                    .current_url_for_view(self.state.view_id)
                    .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                    .or_else(|| {
                        request_initiator
                            .map(ToString::to_string)
                            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                    })
                    .or_else(|| {
                        let r = CefString::from(&request.referrer_url()).to_string();
                        (r.starts_with("http://") || r.starts_with("https://")).then_some(r)
                    })
                    .unwrap_or_else(|| req_url.clone())
            };
            self.state.ctx.shield.create_resource_request_handler(
                self.state.view_id,
                &req_url,
                source_url,
            )
        }
        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            _status: TerminationStatus,
            code: i32,
            _error: Option<&CefString>,
        ) {
            self.state.reset_document_state();
            self.state.a11y.on_renderer_exited();
            self.state
                .ctx
                .reader
                .fail_pending_for_view(self.state.view_id, "renderer process terminated");
            self.state.report(Update::RendererExited(code), &[]);
        }
    }
}

wrap_load_handler! {
    struct MultiLoads { state: Arc<MultiViewBridge> }
    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            browser: Option<&mut Browser>,
            busy: i32,
            back: i32,
            forward: i32,
        ) {
            self.state.report(
                Update::Loading {
                    busy: busy != 0,
                    back: back != 0,
                    forward: forward != 0,
                },
                &[],
            );
            #[cfg(target_os = "linux")]
            if busy == 0
                && let Some(accel) = &self.state.ctx.accel
            {
                let doc = self.state.document();
                accel.lock().unwrap().on_document_loaded(
                    self.state.view_id,
                    doc,
                    browser.as_deref(),
                );
            }
        }
        fn on_load_start(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition: TransitionType,
        ) {
            let Some(frame) = frame.filter(|f| f.is_main() != 0) else { return };
            let url = CefString::from(&frame.url()).to_string();
            let document = self.state.document.fetch_add(1, Ordering::Relaxed) + 1;
            self.state.ime.lock().unwrap().reset_for_document();
            *self.state.last_favicon_key.lock().unwrap() = None;
            let zoom_level = self.state.state.lock().unwrap().zoom_level;
            if zoom_level != 0.0
                && let Some(host) = browser.as_deref().and_then(|b| b.host())
            {
                host.set_zoom_level(zoom_level);
            }
            self.state.reset_document_state();
            self.state
                .ctx
                .downloads_media
                .on_document_committed(self.state.view_id, document);
            self.state
                .ctx
                .webauthn
                .on_document_committed(self.state.view_id, &url);
            self.state
                .ctx
                .shield
                .on_load_start_main_frame(self.state.view_id, frame, &url);
            self.state.ctx.apply_styles(self.state.view_id, frame, &url, &Default::default());
            let resolved = if (self.state.child.is_some() && url == "about:blank")
                || self.state.devtools_target.is_some()
                && (url.starts_with("devtools://")
                    || url.starts_with("chrome-devtools://")
                    || url == "about:blank")
            {
                Some(Route::Web(url.clone()))
            } else {
                Route::resolve_navigable(&url)
            };
            let is_local = self.state.devtools_target.is_some()
                || resolved.as_ref().is_none_or(Route::is_local);
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.ctx.accel {
                accel
                    .lock()
                    .unwrap()
                    .on_document_committed(self.state.view_id, document, is_local);
            }
            let update = resolved
                .map(Update::Committed)
                .unwrap_or_else(|| Update::Failed("Unsupported origin".into()));
            self.state.report(update, &[]);
            self.state.a11y.on_document_committed(document);
            if let Some(host) = browser.and_then(|b| b.host()) {
                let (dark, bg_rgb) = *self.state.ctx.color_scheme.lock().unwrap();
                apply_color_scheme_cdp(&host, &self.state.ctx.next_cdp_id, dark, bg_rgb);
                if self.state.a11y.is_enabled() {
                    host.set_accessibility_state(State::ENABLED);
                }
            }
        }
        fn on_load_end(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _http_status: i32,
        ) {
            if !frame.is_some_and(|f| f.is_main() != 0) {
                return;
            }
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.ctx.accel {
                let doc = self.state.document();
                accel.lock().unwrap().on_document_loaded(
                    self.state.view_id,
                    doc,
                    browser.as_deref(),
                );
            }
        }
        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            code: Errorcode,
            error: Option<&CefString>,
            _url: Option<&CefString>,
        ) {
            if code != Errorcode::ABORTED && frame.is_some_and(|f| f.is_main() != 0) {
                let reason = error
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "Load failed".into());
                self.state.report(Update::Failed(reason), &[]);
            }
        }
    }
}

wrap_display_handler! {
    struct MultiDisplay { state: Arc<MultiViewBridge> }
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
        fn on_favicon_urlchange(
            &self,
            browser: Option<&mut Browser>,
            icon_urls: Option<&mut CefStringList>,
        ) {
            let Some(browser) = browser else { return };
            let Some(icon_urls) = icon_urls else { return };
            let urls = extract_cef_string_list(icon_urls);
            let Some(chosen_url) = pick_best_favicon_url(&urls) else {
                return;
            };
            let page_url = browser
                .main_frame()
                .map(|frame| CefString::from(&frame.url()).to_string())
                .unwrap_or_default();
            {
                let mut last = self.state.last_favicon_key.lock().unwrap();
                let key = (page_url.clone(), chosen_url.clone());
                if last.as_ref() == Some(&key) {
                    return;
                }
                *last = Some(key);
            }
            // Let Chromium cache within the requesting profile. A process-wide
            // URL map would mix private and ordinary site icons.
            if let Some(host) = browser.host() {
                let mut cb = FaviconDownloadCallback::new(
                    Arc::clone(&self.state),
                    page_url,
                    chosen_url.clone(),
                );
                host.download_image(Some(&chosen_url.as_str().into()), 1, 64, 0, Some(&mut cb));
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
        fn on_media_access_change(
            &self,
            _browser: Option<&mut Browser>,
            has_video_access: i32,
            has_audio_access: i32,
        ) {
            self.state.ctx.downloads_media.on_media_access_change(
                self.state.view_id,
                has_video_access != 0,
                has_audio_access != 0,
            );
        }
    }
}

const MAX_FAVICON_BYTES: usize = 65_536;

fn extract_cef_string_list(list: &CefStringList) -> Vec<String> {
    let raw: *const sys::_cef_string_list_t = list.into();
    if raw.is_null() {
        return Vec::new();
    }
    let raw_mut = raw as *mut sys::_cef_string_list_t;
    // SAFETY: `list` is a valid borrowed `CefStringList` from CEF for the duration of this call.
    let count = unsafe { sys::cef_string_list_size(raw_mut) };
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        // SAFETY: `value` is zero-initialized and populated by `cef_string_list_value`.
        let mut value: sys::_cef_string_utf16_t = unsafe { std::mem::zeroed() };
        let ok = unsafe { sys::cef_string_list_value(raw_mut, idx, &mut value) };
        if ok > 0 {
            let s = CefString::from(std::ptr::from_ref(&value)).to_string();
            unsafe { sys::cef_string_utf16_clear(&mut value) };
            if !s.is_empty() {
                out.push(s);
            }
        }
    }
    out
}

fn pick_best_favicon_url(urls: &[String]) -> Option<String> {
    let candidates: Vec<&String> = urls
        .iter()
        .filter(|u| {
            let lower = u.trim().to_ascii_lowercase();
            lower.starts_with("https://") || lower.starts_with("http://")
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    for ext in [".png", ".webp", ".svg", ".ico"] {
        if let Some(found) = candidates.iter().find(|u| {
            let base = u.split('?').next().unwrap_or(u).to_ascii_lowercase();
            base.ends_with(ext)
        }) {
            return Some((*found).clone());
        }
    }
    Some(candidates[0].clone())
}

wrap_download_image_callback! {
    struct FaviconDownloadCallback {
        state: Arc<MultiViewBridge>,
        page_url: String,
        icon_url: String,
    }
    impl DownloadImageCallback {
        fn on_download_image_finished(
            &self,
            _image_url: Option<&CefString>,
            _http_status_code: i32,
            image: Option<&mut Image>,
        ) {
            let Some(image) = image else { return };
            if image.is_empty() != 0 {
                return;
            }
            let mut w = 0i32;
            let mut h = 0i32;
            let binary = image
                .as_png(2.0, 1, Some(&mut w), Some(&mut h))
                .or_else(|| image.as_png(1.0, 1, Some(&mut w), Some(&mut h)));
            let Some(binary) = binary else { return };
            let size = binary.size();
            if size == 0 || size > MAX_FAVICON_BYTES {
                return;
            }
            let mut bytes = vec![0u8; size];
            let copied = binary.data(Some(&mut bytes), 0);
            bytes.truncate(copied);
            if bytes.is_empty() || bytes.len() > MAX_FAVICON_BYTES {
                return;
            }
            if !self.state.last_favicon_key.lock().unwrap().as_ref()
                .is_some_and(|(page,icon)| page == &self.page_url && icon == &self.icon_url) {
                return;
            }
            write_extension_event(
                &self.state.ctx.socket,
                &self.state.ctx.extended_events,
                &HelperExtensionEvent::FaviconUpdated {
                    view_id: self.state.view_id,
                    page_url: self.page_url.clone(),
                    mime_type: "image/png".into(),
                    bytes,
                },
            );
        }
    }
}

wrap_render_handler! {
    struct MultiView { state: Arc<MultiViewBridge> }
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
                if let Some(accel) = &self.state.ctx.accel {
                    accel.lock().unwrap().on_popup_show(self.state.view_id, true);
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
                if let Some(accel) = &self.state.ctx.accel {
                    accel.lock().unwrap().on_popup_show(self.state.view_id, false);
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
                if let Some(accel) = &self.state.ctx.accel {
                    accel.lock().unwrap().on_popup_size(self.state.view_id);
                }
                self.state.report(Update::PopupRect { popup_id: id, rect: logical }, &[]);
            } else {
                popup.pending_rect = Some(logical);
            }
        }
        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            kind: PaintElementType,
            _dirty: Option<&[Rect]>,
            buffer: *const u8,
            width: i32,
            height: i32,
        ) {
            if buffer.is_null() || width <= 0 || height <= 0 || self.state.document() == 0 {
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
                if (width, height) != (rect.width as u32, rect.height as u32)
                    && (width.abs_diff(expected.0) > 1 || height.abs_diff(expected.1) > 1)
                {
                    return;
                }
                let Ok(size) = pixel_bytes(width, height) else { return; };
                // SAFETY: CEF owns the callback's BGRA buffer until on_paint returns.
                let bytes = unsafe { std::slice::from_raw_parts(buffer, size) };
                self.state
                    .report(Update::PopupPaint { popup_id, rect, width, height }, bytes);
                return;
            }
            #[cfg(target_os = "linux")]
            if let Some(accel) = &self.state.ctx.accel {
                if kind == PaintElementType::VIEW {
                    accel
                        .lock()
                        .unwrap()
                        .on_unexpected_software_paint(self.state.view_id);
                }
                return;
            }
            if kind != PaintElementType::VIEW {
                return;
            }
            let (width, height) = (width as u32, height as u32);
            let Some((layout, scale_mode, first_fallback)) = self
                .state
                .state
                .lock()
                .unwrap()
                .accept_paint(width, height, Instant::now())
            else {
                return;
            };
            let Ok(size) = pixel_bytes(width, height) else {
                self.state
                    .report(Update::Failed("Window exceeds software frame limit".into()), &[]);
                return;
            };
            // SAFETY: CEF owns the width * height BGRA buffer until OnPaint returns.
            let bytes = unsafe { std::slice::from_raw_parts(buffer, size) };
            if is_incomplete_bgra(bytes, width, height) {
                return;
            }
            if first_fallback {
                eprintln!(
                    "omasium-cef: view {} scale fallback rev {} · requested {}× ({}×{}), painted {}×{}",
                    self.state.view_id,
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
            if let Some(accel) = &self.state.ctx.accel {
                let layout = self.state.layout();
                let doc = self.state.document();
                let popup_snapshot = if kind == PaintElementType::POPUP {
                    let popup = self.state.popup.lock().unwrap();
                    popup
                        .visible
                        .then_some(popup.rect)
                        .flatten()
                        .map(|r| (popup.id, r))
                } else {
                    None
                };
                let retry_delay_ms = accel.lock().unwrap().on_accelerated_paint(
                    self.state.view_id,
                    kind,
                    info,
                    layout,
                    doc,
                    popup_snapshot,
                );
                if let Some(delay_ms) = retry_delay_ms
                    && let Some(browser) = browser
                {
                    let mut task = OomRetryInvalidate::new(browser.identifier());
                    let _ = post_delayed_task(ThreadId::UI, Some(&mut task), delay_ms);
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
    struct MultiScaleFallbackCheck { id: i32, state: Arc<MultiViewBridge>, revision: u64 }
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

// Disk-backed Chrome profiles can initialize asynchronously. CreateBrowserSync
// is legal only after CEF has finished initializing the request context.
wrap_request_context_handler! {
    struct ProfileInit { ctx: std::sync::Weak<MultiTabContext>, key: String }
    impl RequestContextHandler {
        fn on_request_context_initialized(&self, _context: Option<&mut RequestContext>) {
            // Even a synchronous callback must wait for the registry lock to be released.
            if let Some(ctx) = self.ctx.upgrade() {
                let mut task = ProfileReady::new(ctx, self.key.clone());
                post_task(ThreadId::UI, Some(&mut task));
            }
        }
    }
}

wrap_task! {
    struct ProfileReady { ctx: Arc<MultiTabContext>, key: String }
    impl Task {
        fn execute(&self) {
            let waiting = {
                let mut reg = self.ctx.registry.lock().unwrap();
                if reg.shutting_down { return; }
                reg.pending_profiles.remove(&self.key).unwrap_or_default()
            };
            for commands in waiting.into_values() {
                for command in commands {
                    DispatchMulti::new(Arc::clone(&self.ctx), command).execute();
                }
            }
        }
    }
}

wrap_task! {
    struct DispatchMulti { ctx: Arc<MultiTabContext>, command: HostCommand }
    impl Task {
        fn execute(&self) {
            if let HostCommand::ViewControl{view_id,..} | HostCommand::SetHidden{view_id,..}
                | HostCommand::CloseView{view_id,..} | HostCommand::StartDownload{view_id,..} = &self.command {
                let mut reg = self.ctx.registry.lock().unwrap();
                for pending in reg.pending_profiles.values_mut() {
                    if let Some(queue) = pending.get_mut(view_id) {
                        if matches!(self.command, HostCommand::CloseView{..}) {
                            pending.remove(view_id);
                            drop(reg);
                            write_helper_message(&self.ctx.socket, &HelperMessage::ViewClosed {view_id:*view_id}, &[]);
                        } else if queue.len() < 256 {
                            queue.push(self.command.clone());
                        }
                        return;
                    }
                }
            }
            match &self.command {
                HostCommand::CreateView {
                    view_id,
                    route,
                    layout,
                    target_fps,
                    initially_hidden,
                    a11y_enabled,
                    is_private,
                    profile_storage_key,
                } => {
                    let view_id = *view_id;
                    let is_private = *is_private;
                    if is_private {
                        self.ctx.downloads_media.set_view_private(view_id, true);
                    }
                    let mut custom_ctx: Option<RequestContext> = if is_private {
                        let mut reg = self.ctx.registry.lock().unwrap();
                        if reg.private_request_context.is_none() {
                            let settings = RequestContextSettings {
                                cache_path: CefString::default(),
                                persist_session_cookies: 0,
                                ..Default::default()
                            };
                            reg.private_request_context =
                                request_context_create_context(Some(&settings), None);
                        }
                        reg.private_request_context.clone()
                    } else if let Some(key) = profile_storage_key
                        .as_deref()
                        .and_then(sanitize_profile_storage_key)
                    {
                        let mut reg = self.ctx.registry.lock().unwrap();
                        if !reg.profile_request_contexts.contains_key(&key) {
                            let cache_path = if let Some(root) = &self.ctx.root_cache_dir {
                                // Chromium only recognizes profiles immediately below
                                // the user data directory. Nested paths become off-record.
                                let dir = root.join(format!("profile-{key}"));
                                if std::fs::create_dir_all(&dir).is_err() {
                                    write_helper_message(&self.ctx.socket, &HelperMessage::ViewCreateFailed {
                                        view_id, reason: "Cannot open the selected profile directory".into()
                                    }, &[]);
                                    return;
                                }
                                CefString::from(dir.to_string_lossy().as_ref())
                            } else {
                                CefString::default()
                            };
                            let persist_session_cookies =
                                i32::from(self.ctx.root_cache_dir.is_some());
                            let settings = RequestContextSettings {
                                cache_path,
                                persist_session_cookies,
                                ..Default::default()
                            };
                            let mut handler = ProfileInit::new(Arc::downgrade(&self.ctx), key.clone());
                            if let Some(rc) = request_context_create_context(Some(&settings), Some(&mut handler)) {
                                reg.pending_profiles.insert(key.clone(),HashMap::new());
                                reg.profile_request_contexts.insert(key.clone(), rc);
                            }
                        }
                        if let Some(pending) = reg.pending_profiles.get_mut(&key) {
                            pending.insert(view_id,vec![self.command.clone()]);
                            return;
                        }
                        reg.profile_request_contexts.get(&key).cloned()
                    } else {
                        None
                    };
                    if (is_private || profile_storage_key.is_some()) && custom_ctx.is_none() {
                        write_helper_message(&self.ctx.socket, &HelperMessage::ViewCreateFailed {
                            view_id, reason: "Cannot initialize the selected browser context".into()
                        }, &[]);
                        return;
                    }
                    let bridge = self.ctx.new_bridge(view_id, *layout, None);
                    #[cfg(target_os = "linux")]
                    if let Some(accel) = &self.ctx.accel {
                        accel.lock().unwrap().register_view(
                            view_id,
                            GeometryRevision(layout.revision),
                            *initially_hidden,
                        );
                    }
                    let mut client = MultiClient::new(Arc::clone(&bridge));
                    let mut window_info = WindowInfo::default().set_as_windowless(0);
                    window_info.shared_texture_enabled = i32::from(self.ctx.shared_texture_enabled);
                    let fps = (*target_fps).clamp(1, MAX_FRAME_RATE) as i32;
                    let (_, scheme_bg_rgb) = *self.ctx.color_scheme.lock().unwrap();
                    let initial_bg_argb = 0xFF00_0000 | (scheme_bg_rgb & 0x00FF_FFFF);
                    match browser_host_create_browser_sync(
                        Some(&window_info),
                        Some(&mut client),
                        Some(&route.url().into()),
                        Some(&BrowserSettings {
                            windowless_frame_rate: fps,
                            background_color: initial_bg_argb,
                            ..Default::default()
                        }),
                        None,
                        custom_ctx.as_mut(),
                    ) {
                        Some(browser) => {
                            self.ctx.register_browser(bridge, &browser, route.url(), *initially_hidden, *a11y_enabled, is_private);
                            write_helper_message(
                                &self.ctx.socket,
                                &HelperMessage::ViewCreated { view_id },
                                &[],
                            );
                        }
                        None => {
                            #[cfg(target_os = "linux")]
                            if let Some(accel) = &self.ctx.accel {
                                accel.lock().unwrap().remove_view(view_id);
                            }
                            write_helper_message(
                                &self.ctx.socket,
                                &HelperMessage::ViewCreateFailed {
                                    view_id,
                                    reason: "could not create windowless CEF browser".into(),
                                },
                                &[],
                            );
                        }
                    }
                }
                HostCommand::CloseView { view_id, forced } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if *forced {
                        self.ctx
                            .pending_cooperative_close
                            .lock()
                            .unwrap()
                            .remove(view_id);
                        self.ctx
                            .pending_before_unload
                            .lock()
                            .unwrap()
                            .remove(view_id);
                        #[cfg(target_os = "linux")]
                        if let Some(accel) = &self.ctx.accel {
                            accel.lock().unwrap().remove_view(*view_id);
                        }
                    } else {
                        self.ctx
                            .pending_cooperative_close
                            .lock()
                            .unwrap()
                            .insert(*view_id);
                    }
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        host.close_browser(i32::from(*forced));
                    }
                }
                HostCommand::RespondBeforeUnload { view_id, allow } => {
                    let cb = self
                        .ctx
                        .pending_before_unload
                        .lock()
                        .unwrap()
                        .remove(view_id);
                    if let Some(cb) = cb {
                        cb.cont(i32::from(*allow), None);
                        if !*allow {
                            write_extension_event_force(
                                &self.ctx.socket,
                                &HelperExtensionEvent::BeforeUnloadCancelled { view_id: *view_id },
                            );
                        }
                    }
                }
                HostCommand::SetHidden { view_id, hidden } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        #[cfg(target_os = "linux")]
                        let transitioned = if let Some(accel) = &self.ctx.accel {
                            accel.lock().unwrap().on_view_hidden(*view_id, *hidden)
                        } else {
                            true
                        };
                        #[cfg(not(target_os = "linux"))]
                        let transitioned = true;
                        if transitioned {
                            if *hidden {
                                host.was_hidden(1);
                            } else {
                                host.was_hidden(0);
                                host.invalidate(PaintElementType::VIEW);
                            }
                        }
                    }
                }
                HostCommand::ViewControl { view_id, control } => {
                    let entry = {
                        let reg = self.ctx.registry.lock().unwrap();
                        reg.views
                            .get(view_id)
                            .map(|e| (e.browser_id, Arc::clone(&e.bridge)))
                    };
                    let Some((bid, bridge)) = entry else { return };
                    let Some(browser) = browser_host_get_browser_by_identifier(bid) else {
                        return;
                    };
                    let Some(host) = browser.host() else { return };
                    match control {
                        Control::Resize(next) => {
                            let Some(prev) = bridge.state.lock().unwrap().apply_resize(*next) else {
                                return;
                            };
                            #[cfg(target_os = "linux")]
                            if let Some(accel) = &self.ctx.accel {
                                accel
                                    .lock()
                                    .unwrap()
                                    .on_resize(*view_id, GeometryRevision(next.revision));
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
                            bridge.schedule_fallback_check(bid, *next);
                        }
                        Control::SetFrameRate(fps) => {
                            host.set_windowless_frame_rate((*fps).clamp(1, MAX_FRAME_RATE) as i32);
                        }
                        Control::SetZoom(level) => {
                            let level = if level.is_finite() {
                                level.clamp(-8.0, 9.0)
                            } else {
                                0.0
                            };
                            bridge.state.lock().unwrap().zoom_level = level;
                            host.set_zoom_level(level);
                        }
                        Control::Navigate(route) => {
                            if let Some(frame) = browser.main_frame() {
                                frame.load_url(Some(&route.url().into()));
                            }
                        }
                        Control::Reload => browser.reload(),
                        Control::StopLoad => browser.stop_load(),
                        Control::Back => browser.go_back(),
                        Control::Forward => browser.go_forward(),
                        Control::Focus(focused) => host.set_focus(i32::from(*focused)),
                        Control::DismissPopup => host.notify_move_or_resize_started(),
                        Control::CancelCapture => host.send_capture_lost_event(),
                        Control::Input {
                            document,
                            layout_revision,
                            input,
                        } => {
                            if *document != bridge.document() {
                                return;
                            }
                            if matches!(input, Input::Pointer { .. } | Input::Drag(_))
                                && *layout_revision != bridge.layout().revision
                            {
                                return;
                            }
                            input::dispatch_input(&browser, &host, input, &bridge.ime, |update| {
                                bridge.report(update, &[])
                            });
                        }
                        Control::SetAccessibility(enabled) => {
                            bridge.a11y.set_enabled(&host, *enabled);
                        }
                        Control::A11yAction(request) => {
                            bridge.a11y.dispatch_action(&host, request.clone());
                        }
                    }
                }
                HostCommand::Shutdown => {
                    let bids: Vec<i32> = {
                        let mut reg = self.ctx.registry.lock().unwrap();
                        reg.shutting_down = true;
                        reg.views.values().map(|e| e.browser_id).collect()
                    };
                    if bids.is_empty() {
                        quit_message_loop();
                    } else {
                        for bid in bids {
                            if let Some(browser) = browser_host_get_browser_by_identifier(bid)
                                && let Some(host) = browser.host()
                            {
                                host.close_browser(1);
                            }
                        }
                    }
                }
                HostCommand::EnableExtendedEvents { enabled } => {
                    self.ctx.extended_events.store(*enabled, Ordering::Release);
                }
                HostCommand::SetViewPrivacy {
                    view_id,
                    is_private,
                } => {
                    self.ctx
                        .downloads_media
                        .set_view_private(*view_id, *is_private);
                }
                HostCommand::SetFloatingVideo {view_id,active} => {
                    let bid = self.ctx.registry.lock().unwrap().views.get(view_id).map(|entry| entry.browser_id);
                    if let Some(frame) = bid.and_then(browser_host_get_browser_by_identifier).and_then(|b| b.main_frame()) {
                        let script = if *active {
                            include_str!("floating_video.js")
                        } else {
                            "document.dispatchEvent(new Event('omasium-leave-floating-video'));"
                        };
                        frame.execute_java_script(Some(&script.into()), Some(&"omasium://floating-video".into()),0);
                    }
                }
                HostCommand::SetSiteStyles { rules } => {
                    let old = std::mem::replace(&mut *self.ctx.styles.lock().unwrap(), rules.clone());
                    if old != *rules {
                        let views: Vec<_> = self.ctx.registry.lock().unwrap().views.iter()
                            .map(|(&vid, entry)| (vid,entry.browser_id)).collect();
                        for (vid,bid) in views {
                            if let Some(frame) = browser_host_get_browser_by_identifier(bid).and_then(|b| b.main_frame()) {
                                let url = CefString::from(&frame.url()).to_string();
                                self.ctx.apply_styles(vid, &frame, &url, &old);
                            }
                        }
                    }
                }
                HostCommand::SetDefaultShieldMode { mode } => {
                    let registry = &self.ctx.registry;
                    self.ctx.shield.set_default_mode(*mode, |vid| {
                        let bid = registry.lock().unwrap().views.get(&vid).map(|e| e.browser_id)?;
                        browser_host_get_browser_by_identifier(bid).and_then(|b| b.host())
                    });
                }
                HostCommand::SetHostShieldMode { host, mode } => {
                    let registry = &self.ctx.registry;
                    let to_reload = self.ctx.shield.set_host_mode(host, *mode, |vid| {
                        let bid = registry.lock().unwrap().views.get(&vid).map(|e| e.browser_id)?;
                        browser_host_get_browser_by_identifier(bid).and_then(|b| b.host())
                    });
                    for vid in to_reload {
                        let bid = self
                            .ctx
                            .registry
                            .lock()
                            .unwrap()
                            .views
                            .get(&vid)
                            .map(|e| e.browser_id);
                        if let Some(bid) = bid
                            && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        {
                            browser.reload();
                        }
                    }
                }
                HostCommand::AllowShieldHost { host, on_site } => {
                    self.ctx.shield.allow_host_on(host, on_site);
                }
                HostCommand::ZapSelector {
                    view_id,
                    host,
                    selector,
                } => {
                    let browser = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id)
                        .and_then(browser_host_get_browser_by_identifier);
                    self.ctx
                        .shield
                        .zap_selector(*view_id, host, selector, browser.as_ref());
                }
                HostCommand::UndoZapSelector { view_id } => {
                    let browser = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id)
                        .and_then(browser_host_get_browser_by_identifier);
                    self.ctx.shield.undo_last_zap(*view_id, browser.as_ref());
                }
                HostCommand::QueryShieldLog { view_id } => {
                    let snapshot = self.ctx.shield.build_log_snapshot(*view_id);
                    write_extension_event_force(&self.ctx.socket, &snapshot);
                }
                HostCommand::ConfigureDownloads {
                    download_dir,
                    write_origin_xattr,ask_where,
                } => {
                    self.ctx
                        .downloads_media
                        .configure_downloads(download_dir, *write_origin_xattr,*ask_where);
                }
                HostCommand::ResolveDownloadPath{view_id,download_id,path}=>{
                    self.ctx.downloads_media.resolve_path(*view_id,*download_id,path.as_deref());
                }
                HostCommand::StartDownload { view_id, url } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        host.start_download(Some(&url.as_str().into()));
                    }
                }
                HostCommand::PauseDownload { download_id } => {
                    self.ctx.downloads_media.pause_download(*download_id);
                }
                HostCommand::ResumeDownload { download_id } => {
                    self.ctx.downloads_media.resume_download(*download_id);
                }
                HostCommand::CancelDownload { download_id } => {
                    self.ctx.downloads_media.cancel_download(*download_id);
                }
                HostCommand::SetTabMuted { view_id, muted } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        self.ctx
                            .downloads_media
                            .set_tab_muted(*view_id, &host, *muted);
                    }
                }
                HostCommand::WebAuthnResolve {
                    request_id,
                    view_id,
                    response_json,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        self.ctx.webauthn.deliver_resolve(
                            *view_id,
                            request_id,
                            response_json,
                            &host,
                        );
                    }
                }
                HostCommand::WebAuthnReject {
                    request_id,
                    view_id,
                    dom_error_name,
                    message,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        self.ctx.webauthn.deliver_reject(
                            *view_id,
                            request_id,
                            dom_error_name,
                            message,
                            &host,
                        );
                    }
                }
                HostCommand::WebAuthnFallbackToChromium {
                    request_id,
                    view_id,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        self.ctx
                            .webauthn
                            .deliver_fallback_to_chromium(*view_id, request_id, &host);
                    }
                }
                HostCommand::ContextMenuAction { view_id, action } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                    {
                        match action {
                            ContextMenuEditAction::SaveImage { url } => {
                                if let Some(host) = browser.host() {
                                    host.start_download(Some(&url.as_str().into()));
                                }
                            }
                            ContextMenuEditAction::ViewSource => {
                                if let Some(frame) = browser.main_frame() {
                                    frame.view_source();
                                }
                            }
                            other => {
                                if let Some(frame) =
                                    browser.focused_frame().or_else(|| browser.main_frame())
                                {
                                    match other {
                                        ContextMenuEditAction::Undo => frame.undo(),
                                        ContextMenuEditAction::Redo => frame.redo(),
                                        ContextMenuEditAction::Cut => frame.cut(),
                                        ContextMenuEditAction::Copy => frame.copy(),
                                        ContextMenuEditAction::Paste => frame.paste(),
                                        ContextMenuEditAction::SelectAll => frame.select_all(),
                                        ContextMenuEditAction::SaveImage { .. }
                                        | ContextMenuEditAction::ViewSource => {}
                                    }
                                }
                            }
                        }
                    }
                }
                HostCommand::SetColorScheme {
                    dark,
                    background_rgb,
                } => {
                    let bg = *background_rgb & 0x00FF_FFFF;
                    *self.ctx.color_scheme.lock().unwrap() = (*dark, bg);
                    let bids: Vec<i32> = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .values()
                        .map(|e| e.browser_id)
                        .collect();
                    for bid in bids {
                        if let Some(browser) = browser_host_get_browser_by_identifier(bid)
                            && let Some(host) = browser.host()
                        {
                            apply_color_scheme_cdp(&host, &self.ctx.next_cdp_id, *dark, bg);
                        }
                    }
                }
                HostCommand::SetPageStyle {view_id, document, style} => {
                    let bid = self.ctx.registry.lock().unwrap().views.get(view_id)
                        .filter(|e| e.bridge.document() == *document)
                        .map(|e| e.browser_id);
                    if let Some(frame) = bid.and_then(browser_host_get_browser_by_identifier)
                        .and_then(|b| b.main_frame()) {
                        let script = styler::script(style.as_ref());
                        frame.execute_java_script(Some(&script.as_str().into()), Some(&"omasium://styler".into()), 0);
                    }
                }
                HostCommand::ExtractDomSnapshot {
                    view_id,
                    request_id,
                } => {
                    let browser = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id)
                        .and_then(browser_host_get_browser_by_identifier);
                    self.ctx
                        .reader
                        .request_dom_snapshot(*view_id, *request_id, browser.as_ref());
                }
                HostCommand::FetchReaderImage {
                    view_id,
                    request_id,
                    url,
                } => {
                    let browser = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id)
                        .and_then(browser_host_get_browser_by_identifier);
                    let is_private = self.ctx.downloads_media.is_view_private(*view_id);
                    self.ctx.reader.fetch_reader_image(
                        *view_id,
                        *request_id,
                        url,
                        is_private,
                        &self.ctx.shield,
                        browser.as_ref(),
                    );
                }
                HostCommand::OpenDevTools {
                    target_view_id,
                    devtools_view_id,
                    inspect_at,
                    ..
                } => {
                    let (target_bid, existing_dt) = {
                        let reg = self.ctx.registry.lock().unwrap();
                        (
                            reg.views.get(target_view_id).map(|e| e.browser_id),
                            reg.devtools_for_target.get(target_view_id).copied(),
                        )
                    };
                    let Some(target_bid) = target_bid else {
                        return;
                    };
                    let Some(target_browser) = browser_host_get_browser_by_identifier(target_bid)
                    else {
                        return;
                    };
                    let Some(target_host) = target_browser.host() else {
                        return;
                    };
                    let inspect_pt = inspect_at.map(|(x, y)| Point { x, y });
                    if target_host.has_dev_tools() != 0
                        && let Some(existing_dt_id) = existing_dt
                    {
                        if let Some(pt) = inspect_pt.as_ref() {
                            target_host.show_dev_tools(None, None, None, Some(pt));
                        }
                        write_extension_event_force(
                            &self.ctx.socket,
                            &HelperExtensionEvent::DevToolsStateChanged {
                                target_view_id: *target_view_id,
                                devtools_view_id: existing_dt_id,
                                open: true,
                            },
                        );
                        return;
                    }
                    let mut client = MultiDevToolsClient::new(
                        Arc::clone(&self.ctx),
                        *target_view_id,
                        *devtools_view_id,
                    );
                    let window_info = WindowInfo {
                        window_name: CefString::from("DevTools — Omasium"),
                        ..Default::default()
                    };
                    let settings = BrowserSettings::default();
                    target_host.show_dev_tools(
                        Some(&window_info),
                        Some(&mut client),
                        Some(&settings),
                        inspect_pt.as_ref(),
                    );
                }
                HostCommand::CloseDevTools { target_view_id } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(target_view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        host.close_dev_tools();
                    }
                }
                HostCommand::InspectElementAt {
                    target_view_id,
                    x,
                    y,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(target_view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        let pt = Point { x: *x, y: *y };
                        host.show_dev_tools(None, None, None, Some(&pt));
                    }
                }
                HostCommand::SetInspectPicker {
                    target_view_id,
                    active,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(target_view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        let enable_id = self.ctx.next_cdp_id.fetch_add(1, Ordering::Relaxed);
                        let enable_msg = serde_json::json!({
                            "id": enable_id,
                            "method": "Overlay.enable",
                            "params": {}
                        });
                        if let Ok(bytes) = serde_json::to_vec(&enable_msg) {
                            let _ = host.send_dev_tools_message(Some(&bytes));
                        }
                        let mode_id = self.ctx.next_cdp_id.fetch_add(1, Ordering::Relaxed);
                        let mode_msg = if *active {
                            serde_json::json!({
                                "id": mode_id,
                                "method": "Overlay.setInspectMode",
                                "params": {
                                    "mode": "searchForNode",
                                    "highlightConfig": {
                                        "showInfo": true,
                                        "showStyles": true,
                                        "showAccessibilityInfo": true,
                                        "showRulers": false,
                                        "contentColor": { "r": 136, "g": 192, "b": 208, "a": 0.28 },
                                        "paddingColor": { "r": 163, "g": 190, "b": 140, "a": 0.25 },
                                        "borderColor": { "r": 235, "g": 203, "b": 139, "a": 0.45 },
                                        "marginColor": { "r": 208, "g": 135, "b": 112, "a": 0.25 }
                                    }
                                }
                            })
                        } else {
                            serde_json::json!({
                                "id": mode_id,
                                "method": "Overlay.setInspectMode",
                                "params": { "mode": "none" }
                            })
                        };
                        if let Ok(bytes) = serde_json::to_vec(&mode_msg) {
                            let _ = host.send_dev_tools_message(Some(&bytes));
                        }
                    }
                }
                HostCommand::FindInPage {
                    view_id,
                    search_text,
                    forward,
                    match_case,
                    find_next,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        if search_text.is_empty() {
                            host.stop_finding(1);
                        } else {
                            let query = CefString::from(search_text.as_str());
                            host.find(
                                Some(&query),
                                i32::from(*forward),
                                i32::from(*match_case),
                                i32::from(*find_next),
                            );
                        }
                    }
                }
                HostCommand::StopFinding {
                    view_id,
                    clear_selection,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        host.stop_finding(i32::from(*clear_selection));
                    }
                }
                HostCommand::PrintToPdf {
                    view_id,
                    request_id,
                    path,
                    landscape,
                    print_background,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        if let Some(parent) = std::path::Path::new(path).parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let settings = PdfPrintSettings {
                            size: std::mem::size_of::<cef::sys::_cef_pdf_print_settings_t>(),
                            landscape: i32::from(*landscape),
                            print_background: i32::from(*print_background),
                            scale: 1.0,
                            prefer_css_page_size: 1,
                            margin_type: PdfPrintMarginType::DEFAULT,
                            generate_tagged_pdf: 1,
                            generate_document_outline: 1,
                            ..Default::default()
                        };
                        let mut cb = MultiPdfPrintCallback::new(
                            Arc::clone(&self.ctx),
                            *view_id,
                            *request_id,
                        );
                        let cef_path = CefString::from(path.as_str());
                        host.print_to_pdf(Some(&cef_path), Some(&settings), Some(&mut cb));
                    } else {
                        write_extension_event_force(
                            &self.ctx.socket,
                            &HelperExtensionEvent::PdfPrintFinished {
                                view_id: *view_id,
                                request_id: *request_id,
                                path: path.clone(),
                                ok: false,
                            },
                        );
                    }
                }
                HostCommand::RespondPermission {
                    prompt_id,
                    allow,
                    granted_media_mask,
                } => {
                    let media_cb = self
                        .ctx
                        .pending_media_perms
                        .lock()
                        .unwrap()
                        .remove(prompt_id);
                    if let Some((_, cb)) = media_cb {
                        if *allow {
                            cb.cont(*granted_media_mask);
                        } else {
                            cb.cancel();
                        }
                        return;
                    }
                    let browser_cb = self
                        .ctx
                        .pending_browser_perms
                        .lock()
                        .unwrap()
                        .remove(prompt_id);
                    if let Some((_, cb)) = browser_cb {
                        cb.cont(if *allow {
                            PermissionRequestResult::ACCEPT
                        } else {
                            PermissionRequestResult::DENY
                        });
                    }
                }
                HostCommand::SetWebLifecycleState { view_id, frozen } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    let browser = bid.and_then(browser_host_get_browser_by_identifier);
                    self.ctx
                        .cdp
                        .set_web_lifecycle_state(*view_id, *frozen, browser.as_ref());
                }
                HostCommand::FillVaultCredentials {
                    view_id,
                    username,
                    password,
                    submit,
                } => {
                    let bid = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id);
                    if let Some(bid) = bid
                        && let Some(browser) = browser_host_get_browser_by_identifier(bid)
                        && let Some(host) = browser.host()
                    {
                        let user_json = serde_json::to_string(username).unwrap_or_else(|_| "\"\"".into());
                        let pass_json = serde_json::to_string(password).unwrap_or_else(|_| "\"\"".into());
                        let do_submit = if *submit { "true" } else { "false" };
                        let expr = format!(
                            r#"(function(u, p, sub) {{
                                const setVal = (el, val) => {{
                                    if (!el) return false;
                                    const proto = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value');
                                    if (proto && proto.set) proto.set.call(el, val); else el.value = val;
                                    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                                    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                                    return true;
                                }};
                                const visible = (el) => el && !el.disabled && !el.readOnly && el.offsetParent !== null;
                                const pw = Array.from(document.querySelectorAll('input[type="password"]')).find(visible);
                                const form = pw ? pw.form : (document.activeElement && document.activeElement.form);
                                const scope = form || document;
                                const userEl = Array.from(scope.querySelectorAll('input[autocomplete*="username"],input[type="email"],input[name*="user" i],input[name*="login" i],input[name*="email" i],input[type="text"]'))
                                    .find(el => visible(el) && el !== pw);
                                if (u && userEl) setVal(userEl, u);
                                if (p && pw) setVal(pw, p);
                                if (sub && form && typeof form.requestSubmit === 'function') form.requestSubmit();
                                return Boolean((u && userEl) || (p && pw));
                            }})({user_json}, {pass_json}, {do_submit})"#
                        );
                        let cdp_id = self.ctx.next_cdp_id.fetch_add(1, Ordering::Relaxed);
                        let payload = serde_json::json!({
                            "id": cdp_id,
                            "method": "Runtime.evaluate",
                            "params": {
                                "expression": expr,
                                "userGesture": true,
                                "returnByValue": true
                            }
                        });
                        if let Ok(bytes) = serde_json::to_vec(&payload) {
                            let _ = host.send_dev_tools_message(Some(&bytes));
                        }
                    }
                }
                HostCommand::ExecuteCdp {
                    view_id,
                    request_id,
                    method,
                    params,
                    session_id,
                } => {
                    let browser = self
                        .ctx
                        .registry
                        .lock()
                        .unwrap()
                        .views
                        .get(view_id)
                        .map(|e| e.browser_id)
                        .and_then(browser_host_get_browser_by_identifier);
                    self.ctx.cdp.execute_cdp(
                        *view_id,
                        *request_id,
                        method,
                        params,
                        session_id.as_deref(),
                        browser.as_ref(),
                    );
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
wrap_task! {
    struct DispatchMultiFrameControl { ctx: Arc<MultiTabContext>, message: ConsumerMessage }
    impl Task {
        fn execute(&self) {
            if let Some(accel) = &self.ctx.accel {
                accel
                    .lock()
                    .unwrap()
                    .handle_consumer_message(self.message.clone(), &self.ctx.registry);
            }
        }
    }
}

fn run_multi_tab() -> Result<()> {
    ensure!(pages::register(), "could not register local pages");
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let input_stream = socket.try_clone()?;

    #[cfg(target_os = "linux")]
    let (accel, frame_reader, shared_texture_enabled) = match MultiTabAccel::try_init_from_env()? {
        Some(init) => (
            Some(init.accel),
            init.frame_reader,
            init.shared_texture_enabled,
        ),
        None => (None, None, false),
    };
    #[cfg(not(target_os = "linux"))]
    let shared_texture_enabled = false;

    let socket = Arc::new(Mutex::new(socket));
    let extended_events = Arc::new(AtomicBool::new(
        std::env::var_os(EXTENDED_EVENTS_ENV).is_some_and(|v| v != "0" && !v.is_empty()),
    ));
    let emit_socket = Arc::clone(&socket);
    let emit_flag = Arc::clone(&extended_events);
    let emitter: Arc<dyn Fn(HelperExtensionEvent) + Send + Sync> = Arc::new(move |event| {
        write_extension_event(&emit_socket, &emit_flag, &event);
    });
    let shield = shield_handler::ShieldRuntime::from_env(Arc::clone(&emitter));
    let downloads_media = downloads_media::DownloadMediaRuntime::from_env(Arc::clone(&emitter));
    let webauthn = webauthn_bridge::WebAuthnRuntime::new(emitter);
    let reader_socket = Arc::clone(&socket);
    let reader_emitter: reader_bridge::ReaderEmitter = Arc::new(move |event| {
        write_extension_event_force(&reader_socket, &event);
    });
    let reader = reader_bridge::ReaderBridgeRuntime::new(reader_emitter);
    let cdp_socket = Arc::clone(&socket);
    let cdp_emitter: cdp_bridge::CdpEmitter = Arc::new(move |event| {
        write_extension_event_force(&cdp_socket, &event);
    });
    let cdp = cdp_bridge::AutomationCdpRuntime::new(cdp_emitter);

    let initial_dark = std::env::var(INITIAL_DARK_MODE_ENV)
        .ok()
        .map(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
        .unwrap_or(true);
    let initial_bg_rgb = std::env::var(INITIAL_BG_RGB_ENV)
        .ok()
        .and_then(|v| u32::from_str_radix(v.trim().trim_start_matches('#'), 16).ok())
        .map(|rgb| rgb & 0x00FF_FFFF)
        .unwrap_or(if initial_dark { 0x282828 } else { 0xFFFCF0 });

    let root_cache_dir = std::env::var_os(CEF_ROOT_CACHE_ENV)
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from);
    let ctx = Arc::new(MultiTabContext {
        socket,
        extended_events,
        shield,
        downloads_media,
        webauthn,
        reader,
        cdp,
        registry: Arc::new(Mutex::new(MultiTabRegistry {
            views: HashMap::new(),
            private_views: std::collections::BTreeSet::new(),
            private_request_context: None,
            profile_request_contexts: HashMap::new(),
            pending_profiles: HashMap::new(),
            devtools_for_target: HashMap::new(),
            devtools_target_for_view: HashMap::new(),
            shutting_down: false,
        })),
        styles: Mutex::default(),
        color_scheme: Mutex::new((initial_dark, initial_bg_rgb)),
        next_cdp_id: AtomicI32::new(600_000),
        root_cache_dir,
        pending_media_perms: Arc::new(Mutex::new(HashMap::new())),
        pending_browser_perms: Arc::new(Mutex::new(HashMap::new())),
        pending_cooperative_close: Arc::new(Mutex::new(std::collections::BTreeSet::new())),
        pending_before_unload: Arc::new(Mutex::new(HashMap::new())),
        next_perm_prompt_id: AtomicU64::new(1000),
        #[cfg(target_os = "linux")]
        accel,
        shared_texture_enabled,
    });

    #[cfg(target_os = "linux")]
    let frame_input = frame_reader.map(|channel| {
        let frame_ctx = Arc::clone(&ctx);
        thread::Builder::new()
            .name("omasium-frame-rx".into())
            .spawn(move || {
                while let Ok(message) = channel.recv_consumer() {
                    let mut task = DispatchMultiFrameControl::new(Arc::clone(&frame_ctx), message);
                    if post_task(ThreadId::UI, Some(&mut task)) == 0 {
                        break;
                    }
                }
            })
            .expect("spawn multi-tab frame consumer reader thread")
    });

    let cmd_ctx = Arc::clone(&ctx);
    let input = thread::Builder::new()
        .name("omasium-cmd-rx".into())
        .spawn(move || {
            let mut buffered = BufReader::new(input_stream);
            loop {
                let command =
                    receive::<HostCommand>(&mut buffered).unwrap_or(HostCommand::Shutdown);
                let is_shutdown = matches!(command, HostCommand::Shutdown);
                let mut task = DispatchMulti::new(Arc::clone(&cmd_ctx), command);
                if post_task(ThreadId::UI, Some(&mut task)) == 0 || is_shutdown {
                    break;
                }
            }
        })
        .expect("spawn multi-tab command reader thread");

    run_message_loop();

    if let Ok(stream) = ctx.socket.lock() {
        let _ = stream.shutdown(Shutdown::Both);
    }
    #[cfg(target_os = "linux")]
    if let Some(accel) = &ctx.accel {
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
        assert!(st.apply_resize(r1).is_none());
        assert!(
            st.accept_paint(800, 600, t0 + Duration::from_millis(20))
                .is_none()
        );
        assert_eq!(
            st.accept_paint(1600, 1200, t0 + Duration::from_millis(40))
                .map(|(_, m, fb)| (m, fb)),
            Some((ScaleMode::Exact, false))
        );

        let r3 = PageLayout::from_view(3, 800, 600, 1.25);
        assert!(st.apply_resize(r3).is_some());
        let after_grace = st.awaiting_exact_since.unwrap() + SCALE_FALLBACK_GRACE;
        assert_eq!(
            st.accept_paint(800, 600, after_grace)
                .map(|(_, m, fb)| (m, fb)),
            Some((ScaleMode::FallbackLogical, true))
        );
        assert_eq!(
            st.accept_paint(800, 600, after_grace + Duration::from_millis(50))
                .map(|(_, m, fb)| (m, fb)),
            Some((ScaleMode::FallbackLogical, false))
        );
    }

    #[test]
    fn oom_recovery_steps_down_to_two_slots_and_auto_recovers_without_bricking() {
        let mut oom = OomRecoveryState::default();
        let t0 = Instant::now();

        assert_eq!(oom.effective_slot_count(3), 3);
        assert!(oom.can_attempt_paint(t0));

        // First 3 OOM hits step down from 3 -> 2 slots and schedule quick retries.
        for i in 0..3 {
            let decision = oom.on_oom(t0 + Duration::from_millis(i * 10), 3);
            assert_eq!(
                decision,
                OomRecoveryDecision::RetrySoon {
                    delay_ms: GPU_OOM_QUICK_RETRY_MS,
                    slot_count: 2,
                }
            );
            assert_eq!(oom.effective_slot_count(3), 2);
            assert!(oom.can_attempt_paint(t0 + Duration::from_millis(i * 10)));
        }

        // 4th+ OOM enters a 500 ms cooldown pause rather than failing closed permanently.
        let t_pause = t0 + Duration::from_millis(100);
        let pause = oom.on_oom(t_pause, 3);
        assert_eq!(
            pause,
            OomRecoveryDecision::CooldownPause {
                delay_ms: 500,
                slot_count: 2,
            }
        );
        assert!(!oom.can_attempt_paint(t_pause + Duration::from_millis(250)));
        assert!(oom.can_attempt_paint(t_pause + Duration::from_millis(500)));

        // Resize / tab activation / reload clears the cooldown immediately while retaining 2-slot cap.
        let t_pause2 = t_pause + Duration::from_millis(600);
        let _ = oom.on_oom(t_pause2, 3);
        assert!(!oom.can_attempt_paint(t_pause2 + Duration::from_millis(10)));
        oom.on_recovery_trigger();
        assert!(oom.can_attempt_paint(t_pause2 + Duration::from_millis(10)));
        assert_eq!(oom.effective_slot_count(3), 2);
    }
}
