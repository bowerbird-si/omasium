//! Exercise Chromium's renderer without connecting it to the GPUI window.
//! Only the compiled-in document runs. All callbacks below run on CEF's UI thread.
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use anyhow::{Context, Result, ensure};
use cef::*;

const REVIEW: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/review.html"
));
const WIDTH: i32 = 800;
const HEIGHT: i32 = 600;

#[derive(Default)]
struct State {
    ready: Cell<bool>,
    painted: Cell<bool>,
    failure: RefCell<Option<String>>,
}

wrap_client! {
    struct ReviewClient { state: Rc<State> }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(ReviewView::new(self.state.clone()))
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(ReviewResult::new(self.state.clone()))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(ReviewLifetime::new())
        }
    }
}

wrap_display_handler! {
    struct ReviewResult { state: Rc<State> }

    impl DisplayHandler {
        fn on_title_change(&self, browser: Option<&mut Browser>, title: Option<&CefString>) {
            let Some(title) = title.map(ToString::to_string) else { return };
            let Some(browser) = browser else { return };
            if title == "omasium:review:passed" {
                self.state.ready.set(true);
                if let Some(host) = browser.host() {
                    host.invalidate(PaintElementType::VIEW);
                }
            } else if let Some(error) = title.strip_prefix("omasium:review:failed ") {
                self.state.failure.replace(Some(error.to_owned()));
                close_after_callback(browser);
            }
        }
    }
}

wrap_render_handler! {
    struct ReviewView { state: Rc<State> }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = Rect { width: WIDTH, height: HEIGHT, ..Default::default() };
            }
        }
        fn on_paint(&self, browser: Option<&mut Browser>, kind: PaintElementType,
            _dirty: Option<&[Rect]>, buffer: *const u8, width: i32, height: i32) {
            if !self.state.ready.get() || self.state.painted.get() || kind != PaintElementType::VIEW
                || (width, height) != (WIDTH, HEIGHT) || buffer.is_null() {
                return;
            }
            // SAFETY: CEF supplies width * height BGRA pixels for the duration
            // of OnPaint. Copy one pixel now, never retain the buffer.
            let pixel = unsafe { buffer.cast::<[u8; 4]>().read() };
            // Only a completed review has the green top border. Ignore stale
            // frames that were already queued when the title changed.
            if pixel == [0x7c, 0xc0, 0x8e, 0xff] && let Some(browser) = browser {
                self.state.painted.set(true);
                close_after_callback(browser);
            }
        }
    }
}

wrap_life_span_handler! {
    struct ReviewLifetime;
    impl LifeSpanHandler {
        fn on_before_close(&self, _browser: Option<&mut Browser>) {
            quit_message_loop();
        }
    }
}

wrap_task! {
    struct CloseReview { id: i32 }
    impl Task {
        fn execute(&self) {
            if let Some(host) = browser_host_get_browser_by_identifier(self.id).and_then(|b| b.host()) {
                host.close_browser(1);
            }
        }
    }
}

// Software painting may call us while Chromium is notifying observers.
// Destroying WebContents from that stack can trap. Close on the next UI task.
fn close_after_callback(browser: &Browser) {
    let _ = post_task(
        ThreadId::UI,
        Some(&mut CloseReview::new(browser.identifier())),
    );
}

pub fn run() -> Result<()> {
    let state = Rc::new(State::default());
    let mut client = ReviewClient::new(state.clone());
    let data = CefString::from(&base64_encode(Some(REVIEW)));
    let url = CefString::from(format!("data:text/html;charset=utf-8;base64,{data}").as_str());
    let browser = browser_host_create_browser_sync(
        Some(&WindowInfo::default().set_as_windowless(0)),
        Some(&mut client),
        Some(&url),
        Some(&BrowserSettings::default()),
        None,
        None,
    )
    .context("could not create fixture browser")?;
    let mut deadline = CloseReview::new(browser.identifier());
    if post_delayed_task(ThreadId::UI, Some(&mut deadline), 12_000) == 0 {
        browser
            .host()
            .context("missing browser host")?
            .close_browser(1);
    }
    run_message_loop();
    if let Some(error) = state.failure.take() {
        anyhow::bail!("review fixture failed: {error}");
    }
    ensure!(
        state.ready.get(),
        "review fixture closed or timed out before DOM checks passed"
    );
    ensure!(
        state.painted.get(),
        "no {WIDTH}x{HEIGHT} view paint after DOM checks"
    );
    println!("review.html: DOM checks passed, {WIDTH}x{HEIGHT} frame, browser closed");
    Ok(())
}
