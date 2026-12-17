//! Opt-in offscreen frame diagnostic case runner inside `omasium-cef`.
//! Runs one isolated (mode, scale) case against `fixtures/frames.html` with a
//! bounded deadline, reporting pure CEF observations over the private socket.
use std::cell::{Cell, RefCell};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::time::Instant;

use anyhow::{Context, Result};
use cef::*;
use omasium::diagnostics::{
    CefObservation, CornerSamples, Extent, FrameCaseRequest, FrameMode, ObservedCallback,
    ObservedFrame, PageObservation, PlaneMetadata, RectReport, drm_modifier_name, format_modifier,
};
use omasium::{receive, send};

const FRAMES_HTML: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/frames.html"
));
const MAX_DIRTY_RECTS: usize = 64;
const FALLBACK_SOFTWARE_PAINTS_BEFORE_CLOSE: u32 = 3;

struct ProbeState {
    request: FrameCaseRequest,
    closing: Cell<bool>,
    timed_out: Cell<bool>,
    invalidated_after_ready: Cell<bool>,
    software_paint_count: Cell<u32>,
    accelerated_paint_count: Cell<u32>,
    popup_paint_count: Cell<u32>,
    post_ready_fallback_paints: Cell<u32>,
    screen_info_queries: Cell<u32>,
    screen_info_scale_returned: Cell<Option<f32>>,
    page: RefCell<Option<PageObservation>>,
    frame: RefCell<Option<ObservedFrame>>,
    error: RefCell<Option<String>>,
}

impl ProbeState {
    fn new(request: FrameCaseRequest) -> Self {
        Self {
            request,
            closing: Cell::new(false),
            timed_out: Cell::new(false),
            invalidated_after_ready: Cell::new(false),
            software_paint_count: Cell::new(0),
            accelerated_paint_count: Cell::new(0),
            popup_paint_count: Cell::new(0),
            post_ready_fallback_paints: Cell::new(0),
            screen_info_queries: Cell::new(0),
            screen_info_scale_returned: Cell::new(None),
            page: RefCell::new(None),
            frame: RefCell::new(None),
            error: RefCell::new(None),
        }
    }

    fn page_ready_and_moved(&self) -> bool {
        self.page
            .borrow()
            .as_ref()
            .is_some_and(|p| p.ready && p.frame_number >= 2)
    }

    fn request_close(&self, browser: &Browser) {
        if !self.closing.replace(true) {
            close_after_callback(browser);
        }
    }

    fn record_error(&self, message: &str) {
        let mut slot = self.error.borrow_mut();
        if slot.is_none() {
            *slot = Some(message.to_owned());
        }
    }
}

wrap_client! {
    struct FrameClient { state: Rc<ProbeState> }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(FrameRenderHandler::new(self.state.clone()))
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(FrameDisplayHandler::new(self.state.clone()))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(FrameLoadHandler::new(self.state.clone()))
        }
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(FrameRequestHandler::new(self.state.clone()))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(FrameLifeSpanHandler::new())
        }
    }
}

wrap_request_handler! {
    struct FrameRequestHandler { state: Rc<ProbeState> }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _gesture: i32,
            _redirect: i32,
        ) -> i32 {
            let allowed = frame.is_some_and(|f| f.is_main() != 0)
                && request.is_some_and(|r| {
                    CefString::from(&r.url())
                        .to_string()
                        .starts_with("data:text/html;")
                });
            i32::from(!allowed)
        }

        fn on_render_process_terminated(
            &self,
            browser: Option<&mut Browser>,
            _status: TerminationStatus,
            code: i32,
            _error: Option<&CefString>,
        ) {
            self.state
                .record_error(&format!("renderer terminated (code {code})"));
            if let Some(browser) = browser {
                self.state.request_close(browser);
            }
        }
    }
}

wrap_load_handler! {
    struct FrameLoadHandler { state: Rc<ProbeState> }

    impl LoadHandler {
        fn on_load_error(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            code: Errorcode,
            _error: Option<&CefString>,
            _url: Option<&CefString>,
        ) {
            if code != Errorcode::ABORTED && frame.is_some_and(|f| f.is_main() != 0) {
                self.state
                    .record_error(&format!("main frame load error ({code:?})"));
                if let Some(browser) = browser {
                    self.state.request_close(browser);
                }
            }
        }
    }
}

wrap_display_handler! {
    struct FrameDisplayHandler { state: Rc<ProbeState> }

    impl DisplayHandler {
        fn on_title_change(&self, browser: Option<&mut Browser>, title: Option<&CefString>) {
            let Some(title) = title.map(ToString::to_string) else {
                return;
            };
            let Some(browser) = browser else {
                return;
            };
            if let Some(json) = title.strip_prefix("omasium:frames:") {
                if let Some(code) = json.strip_prefix("failed:") {
                    let sanitized = match code {
                        "static_content" | "corners" | "select" => code,
                        _ => "fixture_check_failed",
                    };
                    self.state.record_error(&format!("fixture failed: {sanitized}"));
                    self.state.request_close(browser);
                    return;
                }
                if let Ok(page) = serde_json::from_str::<PageObservation>(json) {
                    let ready_moved = page.ready && page.frame_number >= 2;
                    self.state.page.replace(Some(page));
                    // An earlier paint can be the blank initial document. Only
                    // close from a paint after the fixture signals readiness.
                    if ready_moved && !self.state.invalidated_after_ready.replace(true)
                        && let Some(host) = browser.host()
                    {
                        host.invalidate(PaintElementType::VIEW);
                    }
                }
            }
        }
    }
}

wrap_render_handler! {
    struct FrameRenderHandler { state: Rc<ProbeState> }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = Rect {
                    x: 0,
                    y: 0,
                    width: self.state.request.logical_view.width,
                    height: self.state.request.logical_view.height,
                };
            }
        }

        fn screen_info(
            &self,
            _browser: Option<&mut Browser>,
            info: Option<&mut ScreenInfo>,
        ) -> i32 {
            let Some(info) = info else { return 0 };
            let scale = self.state.request.scale;
            info.device_scale_factor = scale;
            info.depth = 24;
            info.depth_per_component = 8;
            info.is_monochrome = 0;
            info.rect = Rect {
                x: 0,
                y: 0,
                width: self.state.request.logical_view.width,
                height: self.state.request.logical_view.height,
            };
            info.available_rect = info.rect.clone();
            self.state
                .screen_info_queries
                .set(self.state.screen_info_queries.get().saturating_add(1));
            self.state.screen_info_scale_returned.set(Some(scale));
            1
        }

        fn on_paint(
            &self,
            browser: Option<&mut Browser>,
            kind: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: i32,
            height: i32,
        ) {
            let started = Instant::now();
            if kind == PaintElementType::POPUP {
                self.state
                    .popup_paint_count
                    .set(self.state.popup_paint_count.get().saturating_add(1));
                return;
            }
            if kind != PaintElementType::VIEW || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            self.state
                .software_paint_count
                .set(self.state.software_paint_count.get().saturating_add(1));

            let (dirty_regions, dirty_region_total) = capture_dirty_rects(dirty_rects);
            let corners_bgra = sample_corners_bgra(buffer, width as usize, height as usize);
            // The DOM title and compositor queues can arrive out of order.
            // A transparent initial surface can arrive even after frame #2.
            // Wait for the animated fixture's opaque corners within the same
            // deadline, retaining the actual callback count for the report.
            if self.state.request.mode == FrameMode::Software
                && [
                    &corners_bgra.top_left, &corners_bgra.top_right,
                    &corners_bgra.bottom_left, &corners_bgra.bottom_right,
                ].iter().any(|pixel| pixel.ends_with("00"))
            {
                return;
            }
            let stride = (width as u32).saturating_mul(4);
            let size = u64::from(stride).saturating_mul(height as u64);
            let duration_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;

            let observed = ObservedFrame {
                callback: FrameMode::Software,
                visible_size: Extent { width, height },
                coded_size: Some(Extent { width, height }),
                visible_rect: Some(RectReport {
                    x: 0,
                    y: 0,
                    width,
                    height,
                }),
                content_rect: Some(RectReport {
                    x: 0,
                    y: 0,
                    width,
                    height,
                }),
                dirty_regions,
                dirty_region_total,
                format: "BGRA_8888".into(),
                plane_count: 1,
                planes: vec![PlaneMetadata {
                    stride,
                    offset: 0,
                    size,
                    has_fd: false,
                }],
                modifier: None,
                modifier_name: None,
                timestamp: None,
                capture_counter: None,
                callback_duration_us: duration_us,
                corners_bgra: Some(corners_bgra),
            };

            let keep = self.state.request.mode == FrameMode::Software
                || self
                    .state
                    .frame
                    .borrow()
                    .as_ref()
                    .is_none_or(|f| f.callback != FrameMode::Accelerated);
            if keep {
                self.state.frame.replace(Some(observed));
            }

            if self.state.page_ready_and_moved()
                && let Some(browser) = browser
            {
                match self.state.request.mode {
                    FrameMode::Software => self.state.request_close(browser),
                    FrameMode::Accelerated if self.state.accelerated_paint_count.get() == 0 => {
                        let count = self.state.post_ready_fallback_paints.get().saturating_add(1);
                        self.state.post_ready_fallback_paints.set(count);
                        if count >= FALLBACK_SOFTWARE_PAINTS_BEFORE_CLOSE {
                            self.state.request_close(browser);
                        }
                    }
                    FrameMode::Accelerated => {}
                }
            }
        }

        fn on_accelerated_paint(
            &self,
            browser: Option<&mut Browser>,
            kind: PaintElementType,
            dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            let started = Instant::now();
            if kind == PaintElementType::POPUP {
                self.state
                    .popup_paint_count
                    .set(self.state.popup_paint_count.get().saturating_add(1));
                return;
            }
            if kind != PaintElementType::VIEW {
                return;
            }
            self.state
                .accelerated_paint_count
                .set(self.state.accelerated_paint_count.get().saturating_add(1));

            let Some(info) = info else {
                return;
            };
            let (dirty_regions, dirty_region_total) = capture_dirty_rects(dirty_rects);
            let plane_count = info.plane_count.clamp(0, info.planes.len() as i32) as usize;
            let planes = info.planes[..plane_count]
                .iter()
                .map(|plane| PlaneMetadata {
                    stride: plane.stride,
                    offset: plane.offset,
                    size: plane.size,
                    // Never record or retain CEF's borrowed file descriptor.
                    has_fd: plane.fd >= 0,
                })
                .collect();

            let visible_rect = rect_to_report(&info.extra.visible_rect);
            let content_rect = rect_to_report(&info.extra.content_rect);
            let coded_size = Extent {
                width: info.extra.coded_size.width,
                height: info.extra.coded_size.height,
            };
            let visible_size = if visible_rect.width > 0 && visible_rect.height > 0 {
                Extent {
                    width: visible_rect.width,
                    height: visible_rect.height,
                }
            } else {
                coded_size
            };

            let format = if info.format == ColorType::BGRA_8888 {
                "BGRA_8888".to_owned()
            } else if info.format == ColorType::RGBA_8888 {
                "RGBA_8888".to_owned()
            } else {
                format!("UNKNOWN({})", info.format.get_raw())
            };

            let duration_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            let observed = ObservedFrame {
                callback: FrameMode::Accelerated,
                visible_size,
                coded_size: Some(coded_size),
                visible_rect: Some(visible_rect),
                content_rect: Some(content_rect),
                dirty_regions,
                dirty_region_total,
                format,
                plane_count: plane_count as u32,
                planes,
                modifier: Some(format_modifier(info.modifier)),
                modifier_name: drm_modifier_name(info.modifier).map(str::to_owned),
                timestamp: Some(info.extra.timestamp),
                capture_counter: (info.extra.has_capture_counter != 0)
                    .then_some(info.extra.capture_counter),
                callback_duration_us: duration_us,
                corners_bgra: None,
            };
            self.state.frame.replace(Some(observed));

            if self.state.page_ready_and_moved()
                && let Some(browser) = browser
            {
                self.state.request_close(browser);
            }
        }
    }
}

wrap_life_span_handler! {
    struct FrameLifeSpanHandler;
    impl LifeSpanHandler {
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            quit_message_loop();
        }
    }
}

wrap_task! {
    struct CloseProbe { id: i32 }
    impl Task {
        fn execute(&self) {
            if let Some(host) = browser_host_get_browser_by_identifier(self.id).and_then(|b| b.host()) {
                host.close_browser(1);
            }
        }
    }
}

wrap_task! {
    struct DeadlineClose { id: i32, state: Rc<ProbeState> }
    impl Task {
        fn execute(&self) {
            if !self.state.closing.replace(true) {
                self.state.timed_out.set(true);
                if let Some(host) = browser_host_get_browser_by_identifier(self.id).and_then(|b| b.host()) {
                    host.close_browser(1);
                } else {
                    quit_message_loop();
                }
            }
        }
    }
}

// Never close synchronously inside a paint callback (can trap inside Chromium's
// WebContents destructor). Always defer close to the next CEF UI task.
fn close_after_callback(browser: &Browser) {
    let _ = post_task(
        ThreadId::UI,
        Some(&mut CloseProbe::new(browser.identifier())),
    );
}

fn rect_to_report(rect: &Rect) -> RectReport {
    RectReport {
        x: rect.x,
        y: rect.y,
        width: rect.width,
        height: rect.height,
    }
}

fn capture_dirty_rects(dirty_rects: Option<&[Rect]>) -> (Vec<RectReport>, usize) {
    let Some(rects) = dirty_rects else {
        return (Vec::new(), 0);
    };
    let total = rects.len();
    let captured = rects
        .iter()
        .take(MAX_DIRTY_RECTS)
        .map(rect_to_report)
        .collect();
    (captured, total)
}

fn sample_corners_bgra(buffer: *const u8, width: usize, height: usize) -> CornerSamples {
    let pixel_at = |x: usize, y: usize| -> String {
        let offset = (y * width + x) * 4;
        // SAFETY: CEF supplies width * height * 4 readable BGRA bytes for the
        // duration of OnPaint, and x < width, y < height.
        let px = unsafe { buffer.add(offset).cast::<[u8; 4]>().read() };
        format!("{:02x}{:02x}{:02x}{:02x}", px[0], px[1], px[2], px[3])
    };
    let max_x = width.saturating_sub(1);
    let max_y = height.saturating_sub(1);
    CornerSamples {
        top_left: pixel_at(0, 0),
        top_right: pixel_at(max_x, 0),
        bottom_left: pixel_at(0, max_y),
        bottom_right: pixel_at(max_x, max_y),
    }
}

pub fn run() -> Result<()> {
    let started = Instant::now();
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let request: FrameCaseRequest =
        receive(&socket).context("failed to read frame case request")?;

    let state = Rc::new(ProbeState::new(request.clone()));
    let mut client = FrameClient::new(state.clone());

    let mut window_info = WindowInfo::default().set_as_windowless(0);
    window_info.shared_texture_enabled = i32::from(request.mode == FrameMode::Accelerated);

    let encoded = CefString::from(&base64_encode(Some(FRAMES_HTML)));
    let url = CefString::from(format!("data:text/html;charset=utf-8;base64,{encoded}").as_str());
    let browser_settings = BrowserSettings {
        windowless_frame_rate: 30,
        ..Default::default()
    };

    let browser = browser_host_create_browser_sync(
        Some(&window_info),
        Some(&mut client),
        Some(&url),
        Some(&browser_settings),
        None,
        None,
    )
    .context("could not create frame diagnostic browser")?;

    let id = browser.identifier();
    if let Some(host) = browser.host() {
        host.notify_screen_info_changed();
    }

    let mut deadline = DeadlineClose::new(id, state.clone());
    if post_delayed_task(
        ThreadId::UI,
        Some(&mut deadline),
        request.deadline_ms as i64,
    ) == 0
        && let Some(host) = browser.host()
    {
        state.timed_out.set(true);
        host.close_browser(1);
    }

    run_message_loop();

    let software_paint_count = state.software_paint_count.get();
    let accelerated_paint_count = state.accelerated_paint_count.get();
    let observation = CefObservation {
        actual_callback: ObservedCallback::from_counts(
            software_paint_count,
            accelerated_paint_count,
        ),
        software_paint_count,
        accelerated_paint_count,
        popup_paint_count: state.popup_paint_count.get(),
        screen_info_queries: state.screen_info_queries.get(),
        screen_info_scale_returned: state.screen_info_scale_returned.get(),
        page: state.page.take(),
        frame: state.frame.take(),
        wall_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        timed_out: state.timed_out.get(),
        // Parent verifies clean exit after cef::shutdown().
        clean_shutdown: false,
        error: state.error.take(),
    };
    send(&socket, &observation).context("failed to send frame observation")?;
    Ok(())
}
