//! Live CEF 158 Reader Mode DOM + `getComputedStyle` Snapshot & Shield-Checked
//! Cookieless Figure Image Bridge (`BWB-1578`).
//!
//! Architecture:
//! - Handles `HostCommand::ExtractDomSnapshot` by evaluating
//!   [`omasium_extract::live_dom_snapshot_js()`] via in-process Chromium DevTools
//!   Protocol (`Runtime.evaluate`, `returnByValue: true`, `awaitPromise: false`,
//!   `silent: true`, no open debug port).
//! - Parses the JSON payload into [`omasium_extract::LiveDomSnapshot`], enforces
//!   bounded `<= 4 MiB` HTML + `<= 1 MiB` selection HTML on UTF-8 char boundaries,
//!   and emits `HelperExtensionEvent::DomSnapshotReady` (or an explicit error on
//!   timeout, view close, renderer crash, or JS/CDP failure so GPUI never hangs).
//! - Handles `HostCommand::FetchReaderImage` by validating the URL (`https://` or
//!   `http://localhost` only, rejecting `file://` and private-network SSRF targets),
//!   evaluating `omasium-shield` Layer 2 rules, and downloading via
//!   `CefBrowserHost::DownloadImage` (`is_favicon = 1` strictly cookieless,
//!   `max_image_size = 1600`, `bypass_cache = 0` reusing Chromium's HTTP cache).

use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, Ordering},
};

use cef::*;
use omasium_extract::{LIVE_DOM_SNAPSHOT_MAX_HTML_BYTES, LiveDomSnapshot, live_dom_snapshot_js};
use omasium_shield::NetworkDecision;
use serde_json::{Value, json};

use super::host_protocol::{
    HelperExtensionEvent, MAX_READER_IMAGE_BYTES, base64_encode, validate_reader_image_url,
};
use super::shield_handler::ShieldRuntime;

/// Maximum UTF-8 byte size accepted for `selection_html` (1 MiB).
const MAX_SELECTION_HTML_BYTES: usize = 1024 * 1024;
/// Safety timeout (ms) after which an unanswered CDP DOM snapshot fails cleanly.
const DOM_SNAPSHOT_TIMEOUT_MS: i64 = 3_000;
/// Maximum figure image pixel dimension requested from Chromium (`DownloadImage`).
const READER_IMAGE_MAX_DIM_PX: u32 = 1600;
/// PNG byte threshold above which we re-encode as JPEG (quality 88) to stay lean.
const READER_IMAGE_JPEG_FALLBACK_THRESHOLD: usize = 2 * 1024 * 1024;
/// Bounded LRU capacity for in-helper non-Private Reader figure image cache.
const MAX_HELPER_READER_IMAGE_CACHE: usize = 32;

/// Event emitter forwarding Reader snapshot / image responses onto the control socket.
pub type ReaderEmitter = Arc<dyn Fn(HelperExtensionEvent) + Send + Sync>;

#[derive(Clone, Debug)]
struct PendingDomSnapshot {
    view_id: u64,
    request_id: u64,
    fallback_url: String,
}

#[derive(Clone, Debug)]
struct CachedHelperImage {
    mime_type: String,
    data_b64: String,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct HelperImageLru {
    entries: HashMap<String, CachedHelperImage>,
    order: VecDeque<String>,
}

impl HelperImageLru {
    fn get(&mut self, url: &str) -> Option<CachedHelperImage> {
        let found = self.entries.get(url)?.clone();
        if let Some(pos) = self.order.iter().position(|k| k == url) {
            self.order.remove(pos);
        }
        self.order.push_back(url.to_owned());
        Some(found)
    }

    fn insert(&mut self, url: String, item: CachedHelperImage) {
        if let Some(pos) = self.order.iter().position(|k| k == &url) {
            self.order.remove(pos);
        }
        while self.entries.len() >= MAX_HELPER_READER_IMAGE_CACHE {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                self.entries.clear();
                break;
            }
        }
        self.order.push_back(url.clone());
        self.entries.insert(url, item);
    }
}

/// Process-wide Reader DOM snapshot & figure-image bridge shared across all views.
pub struct ReaderBridgeRuntime {
    emit: ReaderEmitter,
    pending: Mutex<HashMap<i32, PendingDomSnapshot>>,
    next_cdp_id: AtomicI32,
    image_cache: Mutex<HelperImageLru>,
}

impl ReaderBridgeRuntime {
    pub fn new(emit: ReaderEmitter) -> Arc<Self> {
        Arc::new(Self {
            emit,
            pending: Mutex::new(HashMap::new()),
            next_cdp_id: AtomicI32::new(800_000),
            image_cache: Mutex::new(HelperImageLru::default()),
        })
    }

    /// Attach a lightweight per-view CDP observer receiving `Runtime.evaluate` responses.
    pub fn attach_observer(
        self: &Arc<Self>,
        view_id: u64,
        host: &BrowserHost,
    ) -> Option<Registration> {
        let mut observer = ReaderCdpObserver::new(Arc::clone(self), view_id);
        host.add_dev_tools_message_observer(Some(&mut observer))
    }

    /// Dispatch CDP `Runtime.evaluate` with [`live_dom_snapshot_js`] on `view_id`'s main frame.
    pub fn request_dom_snapshot(
        self: &Arc<Self>,
        view_id: u64,
        request_id: u64,
        browser: Option<&Browser>,
    ) {
        let Some(browser) = browser else {
            self.emit_snapshot_error(view_id, request_id, String::new(), "view unavailable");
            return;
        };
        let fallback_url = browser
            .main_frame()
            .map(|f| CefString::from(&f.url()).to_string())
            .unwrap_or_default();
        let Some(host) = browser.host() else {
            self.emit_snapshot_error(
                view_id,
                request_id,
                fallback_url,
                "browser host unavailable",
            );
            return;
        };

        let cdp_id = self.next_cdp_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "id": cdp_id,
            "method": "Runtime.evaluate",
            "params": {
                "expression": live_dom_snapshot_js(),
                "returnByValue": true,
                "awaitPromise": false,
                "silent": true,
            }
        });
        let Ok(bytes) = serde_json::to_vec(&payload) else {
            self.emit_snapshot_error(
                view_id,
                request_id,
                fallback_url,
                "failed to serialize CDP DOM snapshot request",
            );
            return;
        };

        self.pending.lock().unwrap().insert(
            cdp_id,
            PendingDomSnapshot {
                view_id,
                request_id,
                fallback_url: fallback_url.clone(),
            },
        );

        let sent = host.send_dev_tools_message(Some(&bytes));
        if sent == 0 {
            self.pending.lock().unwrap().remove(&cdp_id);
            self.emit_snapshot_error(
                view_id,
                request_id,
                fallback_url,
                "CDP Runtime.evaluate dispatch failed",
            );
            return;
        }

        let mut timeout_task = ReaderSnapshotTimeoutTask::new(Arc::clone(self), cdp_id);
        let _ = post_delayed_task(
            ThreadId::UI,
            Some(&mut timeout_task),
            DOM_SNAPSHOT_TIMEOUT_MS,
        );
    }

    /// Fail any in-flight DOM snapshot requests for `view_id` when the view closes
    /// or its renderer terminates so GPUI falls back cleanly without hanging.
    pub fn fail_pending_for_view(&self, view_id: u64, reason: &str) {
        let removed: Vec<PendingDomSnapshot> = {
            let mut guard = self.pending.lock().unwrap();
            let matching_ids: Vec<i32> = guard
                .iter()
                .filter(|(_, req)| req.view_id == view_id)
                .map(|(&id, _)| id)
                .collect();
            matching_ids
                .into_iter()
                .filter_map(|id| guard.remove(&id))
                .collect()
        };
        for req in removed {
            self.emit_snapshot_error(req.view_id, req.request_id, req.fallback_url, reason);
        }
    }

    /// Fetch a Reader Mode figure image through CEF's cookieless `DownloadImage`
    /// pipeline after enforcing URL/SSRF validation and `omasium-shield` Layer 2 checks.
    pub fn fetch_reader_image(
        self: &Arc<Self>,
        view_id: u64,
        request_id: u64,
        url: &str,
        is_private: bool,
        shield: &ShieldRuntime,
        browser: Option<&Browser>,
    ) {
        if let Err(reason) = validate_reader_image_url(url) {
            self.emit_image_error(view_id, request_id, url, reason);
            return;
        }

        let source_url = shield
            .current_url_for_view(view_id)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .unwrap_or_else(|| url.to_owned());
        match shield
            .shield()
            .check_network_request(url, &source_url, "image")
        {
            NetworkDecision::Cancel | NetworkDecision::RedirectSurrogate { .. } => {
                self.emit_image_error(view_id, request_id, url, "blocked by Shield");
                return;
            }
            NetworkDecision::Allow | NetworkDecision::InjectCsp(_) => {}
        }

        if !is_private && let Some(cached) = self.image_cache.lock().unwrap().get(url) {
            (self.emit)(HelperExtensionEvent::ReaderImageReady {
                view_id,
                request_id,
                url: url.to_owned(),
                mime_type: cached.mime_type,
                data_b64: cached.data_b64,
                width: cached.width,
                height: cached.height,
                error: None,
            });
            return;
        }

        let Some(host) = browser.and_then(|b| b.host()) else {
            self.emit_image_error(view_id, request_id, url, "view unavailable");
            return;
        };

        let mut cb = ReaderImageDownloadCallback::new(
            Arc::clone(self),
            view_id,
            request_id,
            url.to_owned(),
            is_private,
        );
        // `is_favicon = 1` enforces strictly cookieless download (cookies are neither
        // sent nor accepted), `bypass_cache = 0` reuses Chromium's HTTP cache.
        host.download_image(
            Some(&url.into()),
            1,
            READER_IMAGE_MAX_DIM_PX,
            0,
            Some(&mut cb),
        );
    }

    fn handle_cdp_method_result(
        &self,
        view_id: u64,
        message_id: i32,
        success: bool,
        result_bytes: Option<&[u8]>,
    ) {
        let pending = {
            let mut guard = self.pending.lock().unwrap();
            if guard.get(&message_id).is_some_and(|p| p.view_id == view_id) {
                guard.remove(&message_id)
            } else {
                None
            }
        };
        let Some(req) = pending else {
            return;
        };
        let event = parse_cdp_dom_snapshot_result(
            req.view_id,
            req.request_id,
            success,
            result_bytes,
            &req.fallback_url,
        );
        (self.emit)(event);
    }

    fn handle_timeout(&self, cdp_id: i32) {
        let expired = self.pending.lock().unwrap().remove(&cdp_id);
        if let Some(req) = expired {
            self.emit_snapshot_error(
                req.view_id,
                req.request_id,
                req.fallback_url,
                "DOM snapshot evaluation timed out",
            );
        }
    }

    fn emit_snapshot_error(&self, view_id: u64, request_id: u64, url: String, reason: &str) {
        (self.emit)(HelperExtensionEvent::DomSnapshotReady {
            view_id,
            request_id,
            url,
            title: String::new(),
            html: String::new(),
            selection_html: None,
            truncated: false,
            error: Some(reason.to_owned()),
        });
    }

    fn emit_image_error(&self, view_id: u64, request_id: u64, url: &str, reason: &str) {
        (self.emit)(HelperExtensionEvent::ReaderImageReady {
            view_id,
            request_id,
            url: url.to_owned(),
            mime_type: String::new(),
            data_b64: String::new(),
            width: 0,
            height: 0,
            error: Some(reason.to_owned()),
        });
    }
}

/// Truncate a UTF-8 string cleanly at or below `max_bytes` on a character boundary.
pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (input[..end].to_owned(), true)
}

/// Parse a raw CDP `Runtime.evaluate` method response into a typed
/// [`HelperExtensionEvent::DomSnapshotReady`] event, enforcing bounded HTML sizes.
pub fn parse_cdp_dom_snapshot_result(
    view_id: u64,
    request_id: u64,
    success: bool,
    result_bytes: Option<&[u8]>,
    fallback_url: &str,
) -> HelperExtensionEvent {
    let err_event = |msg: String| HelperExtensionEvent::DomSnapshotReady {
        view_id,
        request_id,
        url: fallback_url.to_owned(),
        title: String::new(),
        html: String::new(),
        selection_html: None,
        truncated: false,
        error: Some(msg),
    };

    if !success {
        let reason = result_bytes
            .and_then(|b| serde_json::from_slice::<Value>(b).ok())
            .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_else(|| "CDP Runtime.evaluate failed".to_owned());
        return err_event(reason);
    }

    let Some(bytes) = result_bytes else {
        return err_event("CDP Runtime.evaluate returned empty payload".to_owned());
    };
    let parsed: Value = match serde_json::from_slice(bytes) {
        Ok(v) => v,
        Err(err) => return err_event(format!("invalid CDP JSON response: {err}")),
    };

    if let Some(exc) = parsed.get("exceptionDetails") {
        let msg = exc
            .get("exception")
            .and_then(|e| e.get("description"))
            .and_then(Value::as_str)
            .or_else(|| exc.get("text").and_then(Value::as_str))
            .unwrap_or("JavaScript exception during DOM snapshot");
        return err_event(msg.to_owned());
    }

    let Some(raw_json) = parsed
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
    else {
        return err_event("CDP Runtime.evaluate did not return snapshot JSON string".to_owned());
    };

    let snapshot: LiveDomSnapshot = match serde_json::from_str(raw_json) {
        Ok(s) => s,
        Err(err) => return err_event(format!("invalid LiveDomSnapshot JSON: {err}")),
    };

    let url = if snapshot.url.trim().is_empty() {
        fallback_url.to_owned()
    } else {
        snapshot.url
    };
    let (html, rust_truncated) =
        truncate_utf8_bytes(&snapshot.html, LIVE_DOM_SNAPSHOT_MAX_HTML_BYTES);
    if html.trim().is_empty() {
        return err_event("captured DOM snapshot was empty".to_owned());
    }
    let truncated =
        rust_truncated || snapshot.html.len() >= LIVE_DOM_SNAPSHOT_MAX_HTML_BYTES.saturating_sub(8);
    let selection_html = snapshot.selection_html.and_then(|sel| {
        let (bounded, _) = truncate_utf8_bytes(&sel, MAX_SELECTION_HTML_BYTES);
        (!bounded.trim().is_empty()).then_some(bounded)
    });

    HelperExtensionEvent::DomSnapshotReady {
        view_id,
        request_id,
        url,
        title: snapshot.title,
        html,
        selection_html,
        truncated,
        error: None,
    }
}

fn read_binary_value(bin: &BinaryValue, max_bytes: usize) -> Option<Vec<u8>> {
    let size = bin.size();
    if size == 0 || size > max_bytes {
        return None;
    }
    let mut bytes = vec![0u8; size];
    let copied = bin.data(Some(&mut bytes), 0);
    bytes.truncate(copied);
    (!bytes.is_empty() && bytes.len() <= max_bytes).then_some(bytes)
}

wrap_dev_tools_message_observer! {
    struct ReaderCdpObserver {
        runtime: Arc<ReaderBridgeRuntime>,
        view_id: u64,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: i32,
            success: i32,
            result: Option<&[u8]>,
        ) {
            self.runtime
                .handle_cdp_method_result(self.view_id, message_id, success != 0, result);
        }
    }
}

wrap_task! {
    struct ReaderSnapshotTimeoutTask {
        runtime: Arc<ReaderBridgeRuntime>,
        cdp_id: i32,
    }

    impl Task {
        fn execute(&self) {
            self.runtime.handle_timeout(self.cdp_id);
        }
    }
}

wrap_download_image_callback! {
    struct ReaderImageDownloadCallback {
        runtime: Arc<ReaderBridgeRuntime>,
        view_id: u64,
        request_id: u64,
        url: String,
        is_private: bool,
    }

    impl DownloadImageCallback {
        fn on_download_image_finished(
            &self,
            _image_url: Option<&CefString>,
            http_status_code: i32,
            image: Option<&mut Image>,
        ) {
            let Some(image) = image else {
                self.runtime.emit_image_error(
                    self.view_id,
                    self.request_id,
                    &self.url,
                    &format!("image download failed (HTTP {http_status_code})"),
                );
                return;
            };
            if image.is_empty() != 0 {
                self.runtime.emit_image_error(
                    self.view_id,
                    self.request_id,
                    &self.url,
                    "downloaded image was empty",
                );
                return;
            }

            let mut w = 0i32;
            let mut h = 0i32;
            let mut encoded: Option<(&'static str, Vec<u8>, u32, u32)> = None;

            if let Some(png_bin) = image.as_png(1.0, 1, Some(&mut w), Some(&mut h))
                && w > 0
                && h > 0
                && png_bin.size() <= READER_IMAGE_JPEG_FALLBACK_THRESHOLD
                && let Some(bytes) = read_binary_value(&png_bin, MAX_READER_IMAGE_BYTES)
            {
                encoded = Some(("image/png", bytes, w as u32, h as u32));
            }

            if encoded.is_none()
                && let Some(jpg_bin) = image.as_jpeg(1.0, 88, Some(&mut w), Some(&mut h))
                && w > 0
                && h > 0
                && let Some(bytes) = read_binary_value(&jpg_bin, MAX_READER_IMAGE_BYTES)
            {
                encoded = Some(("image/jpeg", bytes, w as u32, h as u32));
            }

            if encoded.is_none()
                && let Some(png_bin) = image.as_png(1.0, 1, Some(&mut w), Some(&mut h))
                && w > 0
                && h > 0
                && let Some(bytes) = read_binary_value(&png_bin, MAX_READER_IMAGE_BYTES)
            {
                encoded = Some(("image/png", bytes, w as u32, h as u32));
            }

            let Some((mime_type, bytes, width, height)) = encoded else {
                self.runtime.emit_image_error(
                    self.view_id,
                    self.request_id,
                    &self.url,
                    "image exceeded size limit or could not be encoded",
                );
                return;
            };

            let data_b64 = base64_encode(&bytes);
            if !self.is_private {
                self.runtime.image_cache.lock().unwrap().insert(
                    self.url.clone(),
                    CachedHelperImage {
                        mime_type: mime_type.to_owned(),
                        data_b64: data_b64.clone(),
                        width,
                        height,
                    },
                );
            }

            (self.runtime.emit)(HelperExtensionEvent::ReaderImageReady {
                view_id: self.view_id,
                request_id: self.request_id,
                url: self.url.clone(),
                mime_type: mime_type.to_owned(),
                data_b64,
                width,
                height,
                error: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cdp_dom_snapshot_decodes_valid_payload_and_bounds_oversized_html() {
        let snap = LiveDomSnapshot {
            url: "https://en.wikipedia.org/wiki/Rust".into(),
            title: "Rust (programming language) - Wikipedia".into(),
            canonical_url: None,
            site_name: Some("Wikipedia".into()),
            author: None,
            published_at: None,
            html:
                "<html><body><article><h1>Rust</h1><p>Systems language.</p></article></body></html>"
                    .into(),
            selection_html: Some("<p>Systems language.</p>".into()),
        };
        let cdp_resp = json!({
            "result": {
                "type": "string",
                "value": serde_json::to_string(&snap).unwrap(),
            }
        });
        let bytes = serde_json::to_vec(&cdp_resp).unwrap();
        let ev =
            parse_cdp_dom_snapshot_result(7, 42, true, Some(&bytes), "https://fallback.example/");
        match ev {
            HelperExtensionEvent::DomSnapshotReady {
                view_id,
                request_id,
                url,
                title,
                html,
                selection_html,
                truncated,
                error,
            } => {
                assert_eq!(view_id, 7);
                assert_eq!(request_id, 42);
                assert_eq!(url, "https://en.wikipedia.org/wiki/Rust");
                assert_eq!(title, "Rust (programming language) - Wikipedia");
                assert!(html.contains("Systems language."));
                assert_eq!(selection_html.as_deref(), Some("<p>Systems language.</p>"));
                assert!(!truncated);
                assert!(error.is_none());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Oversized > 4 MiB HTML is cleanly bounded on UTF-8 boundaries and marked truncated.
        let huge = format!("<html><body>{}</body></html>", "é".repeat(2_500_000));
        let huge_snap = LiveDomSnapshot {
            url: String::new(),
            title: "Huge".into(),
            html: huge,
            ..Default::default()
        };
        let huge_resp = serde_json::to_vec(&json!({
            "result": {
                "type": "string",
                "value": serde_json::to_string(&huge_snap).unwrap(),
            }
        }))
        .unwrap();
        let ev = parse_cdp_dom_snapshot_result(
            7,
            43,
            true,
            Some(&huge_resp),
            "https://fallback.example/huge",
        );
        match ev {
            HelperExtensionEvent::DomSnapshotReady {
                url,
                html,
                truncated,
                error,
                ..
            } => {
                assert_eq!(url, "https://fallback.example/huge");
                assert!(html.len() <= LIVE_DOM_SNAPSHOT_MAX_HTML_BYTES);
                assert!(truncated);
                assert!(error.is_none());
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parse_cdp_dom_snapshot_reports_cdp_and_js_errors_cleanly() {
        let cdp_err = serde_json::to_vec(&json!({ "message": "Target closed" })).unwrap();
        let ev = parse_cdp_dom_snapshot_result(3, 9, false, Some(&cdp_err), "https://a.test/");
        assert!(matches!(
            ev,
            HelperExtensionEvent::DomSnapshotReady {
                view_id: 3,
                request_id: 9,
                error: Some(ref msg),
                ..
            } if msg.contains("Target closed")
        ));

        let js_exc = serde_json::to_vec(&json!({
            "exceptionDetails": {
                "text": "Uncaught",
                "exception": { "description": "RangeError: stack overflow" }
            }
        }))
        .unwrap();
        let ev = parse_cdp_dom_snapshot_result(3, 10, true, Some(&js_exc), "https://a.test/");
        assert!(matches!(
            ev,
            HelperExtensionEvent::DomSnapshotReady {
                view_id: 3,
                request_id: 10,
                error: Some(ref msg),
                ..
            } if msg.contains("RangeError")
        ));
    }

    #[test]
    fn helper_image_lru_caps_entries_and_evicts_oldest() {
        let mut lru = HelperImageLru::default();
        for i in 0..(MAX_HELPER_READER_IMAGE_CACHE + 5) {
            lru.insert(
                format!("https://cdn.example.com/{i}.png"),
                CachedHelperImage {
                    mime_type: "image/png".into(),
                    data_b64: "AAAA".into(),
                    width: 100,
                    height: 80,
                },
            );
        }
        assert_eq!(lru.entries.len(), MAX_HELPER_READER_IMAGE_CACHE);
        assert!(lru.get("https://cdn.example.com/0.png").is_none());
        assert!(
            lru.get(&format!(
                "https://cdn.example.com/{}.png",
                MAX_HELPER_READER_IMAGE_CACHE + 4
            ))
            .is_some()
        );
    }

    #[test]
    fn runtime_emits_clean_error_when_view_missing_closed_or_timed_out() {
        let emitted = Arc::new(Mutex::new(Vec::<HelperExtensionEvent>::new()));
        let sink = Arc::clone(&emitted);
        let runtime = ReaderBridgeRuntime::new(Arc::new(move |ev| {
            sink.lock().unwrap().push(ev);
        }));

        // Unavailable view immediately emits an error event instead of hanging.
        runtime.request_dom_snapshot(5, 101, None);
        {
            let events = emitted.lock().unwrap();
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                HelperExtensionEvent::DomSnapshotReady {
                    view_id: 5,
                    request_id: 101,
                    error: Some(msg),
                    ..
                } if msg.contains("unavailable")
            ));
        }

        // Pending request expires cleanly on timeout and on view close.
        runtime.pending.lock().unwrap().insert(
            900_001,
            PendingDomSnapshot {
                view_id: 8,
                request_id: 201,
                fallback_url: "https://example.com/a".into(),
            },
        );
        runtime.pending.lock().unwrap().insert(
            900_002,
            PendingDomSnapshot {
                view_id: 8,
                request_id: 202,
                fallback_url: "https://example.com/b".into(),
            },
        );
        runtime.handle_timeout(900_001);
        runtime.fail_pending_for_view(8, "view closed");
        let events = emitted.lock().unwrap();
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[1],
            HelperExtensionEvent::DomSnapshotReady {
                view_id: 8,
                request_id: 201,
                error: Some(msg),
                ..
            } if msg.contains("timed out")
        ));
        assert!(matches!(
            &events[2],
            HelperExtensionEvent::DomSnapshotReady {
                view_id: 8,
                request_id: 202,
                error: Some(msg),
                ..
            } if msg == "view closed"
        ));
    }
}
