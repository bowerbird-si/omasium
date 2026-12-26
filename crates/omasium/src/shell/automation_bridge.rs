//! Live Internal CEF CDP Bridge & Playwright-Grade Automation Runner (`BWB-1595`–`1599`).
//!
//! Bridges `omasium-automation` (`ActionabilityEngine`, `AriaSnapshot`, composable
//! Playwright-style locators, open Shadow DOM piercing, and the sandboxed Lua 5.4
//! workflow runtime `run_lua_workflow`) to real visible CEF tabs strictly over
//! Chromium's in-process `CefBrowserHost::SendDevToolsMessage` + `DevToolsMessageObserver`
//! via `HostCommand::ExecuteCdp` / `HelperExtensionEvent::CdpResponse`.
//!
//! ZERO external `--remote-debugging-port` or TCP/WebSocket server is ever opened.
//! All blocking waits run on a dedicated worker thread so GPUI's foreground render loop
//! never stalls.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use omasium_automation::{
    ActionKind, ActionOptions, ActionTarget, ActionabilityEngine, AriaSnapshot, AutomationError,
    BoundingBox, CancelToken, ComputedVisibility, ElementProbe, EventSubscriptionId, Locator,
    LocatorSegment, LuaWorkflowConfig, LuaWorkflowLimits, NavigationResult, NetworkRequest,
    NetworkResponse, PageBackend, PageEvent, PendingRouteRequest, RoleOptions, RouteAction,
    RouteHandler, RouteId, ScreenshotArtifact, ScreenshotOptions, SelectorAtom, SessionAuthority,
    SnapshotNode, TabMeta, UrlPattern, WaitState, discover_workflows, normalize_snapshot_ref,
    normalize_ws, redact_url_origin, redact_url_origin_path, redact_url_pattern, run_lua_workflow,
    text_matches,
};
use omasium_broker::CallerIdentity;
use omasium_extract::{
    ExtractMode, ExtractOptions, HeaderFormat, extract_html, live_dom_snapshot_js,
};
use omasium_protocol::{ActionRequest, ActionResponse, ActionStatus};
use serde_json::{Value, json};

use crate::engine::HostSender;

use super::host_protocol::HostCommand;

/// Abstraction over sending [`HostCommand`] frames so [`LiveCdpBridge`] and
/// [`LiveCdpPageBackend`] can be unit-tested in memory without a live CEF process.
pub trait HostCommandSender: Send + Sync {
    fn send_host_command(&self, command: &HostCommand);
}

impl HostCommandSender for HostSender {
    fn send_host_command(&self, command: &HostCommand) {
        self.send(command);
    }
}

/// Reply payload delivered from `omasium-cef` (`HelperExtensionEvent::CdpResponse`) to a waiting worker.
#[derive(Clone, Debug)]
pub struct CdpCallReply {
    pub view_id: u64,
    pub ok: bool,
    pub result: Value,
    pub error: Option<String>,
}

/// Thread-safe correlation table routing `HostCommand::ExecuteCdp` → `HelperExtensionEvent::CdpResponse`.
struct Subscription {
    view_id: u64,
    tab_id: String,
    events: Vec<PageEvent>,
    closed: Option<&'static str>,
}

pub struct LiveCdpBridge {
    events: Mutex<HashMap<u64, Subscription>>,
    next_request_id: AtomicU64,
    pending: Mutex<HashMap<u64, (u64, mpsc::SyncSender<CdpCallReply>)>>,
}

impl Default for LiveCdpBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveCdpBridge {
    #[must_use]
    pub fn new() -> Self {
        Self {
            events: Mutex::default(),
            next_request_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// Delivery is synchronous with the shell's view event stream. Draining a
    /// queue acknowledges that ordered batch. Each workflow owns its handles.
    fn deliver(&self, view: u64, make: impl Fn(&str) -> PageEvent) {
        for sub in self
            .events
            .lock()
            .unwrap()
            .values_mut()
            .filter(|s| s.view_id == view && s.closed.is_none())
        {
            if sub.events.len() >= 64 {
                sub.events.clear();
                sub.closed = Some("Page event queue overflow");
                continue;
            }
            let event = make(&sub.tab_id).redacted();
            if matches!(event, PageEvent::Navigation(_)) {
                sub.closed = Some("The subscribed document was replaced");
            }
            sub.events.push(event);
        }
    }

    pub fn navigation(&self, view: u64, document: u64, url: &str, now_ms: u64) {
        self.deliver(view, |tab| {
            PageEvent::Navigation(omasium_automation::network::NavigationEvent {
                tab_id: tab.to_owned(),
                url: url.into(),
                title: String::new(),
                document_revision: document,
                http_status: None,
                timestamp_ms: now_ms,
            })
        });
    }

    pub fn download(&self, view: u64, event: omasium_automation::DownloadEvent) {
        self.deliver(view, |_| PageEvent::Download(event.clone()));
    }

    /// Execute a single internal CEF CDP method against `view_id` and wait up to `timeout`.
    pub fn call<S: HostCommandSender + ?Sized>(
        &self,
        sender: &S,
        view_id: u64,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending
            .lock()
            .unwrap()
            .insert(request_id, (view_id, tx));

        sender.send_host_command(&HostCommand::ExecuteCdp {
            view_id,
            request_id,
            method: method.to_owned(),
            params,
            session_id: session_id.map(ToOwned::to_owned),
        });

        match rx.recv_timeout(timeout) {
            Ok(reply) if reply.ok => Ok(reply.result),
            Ok(reply) => Err(reply
                .error
                .unwrap_or_else(|| format!("CDP method '{method}' failed"))),
            Err(_) => {
                self.pending.lock().unwrap().remove(&request_id);
                Err(format!(
                    "CDP method '{method}' timed out after {} ms",
                    timeout.as_millis()
                ))
            }
        }
    }

    /// Deliver a `HelperExtensionEvent::CdpResponse` arriving on GPUI's event loop.
    pub fn complete(&self, request_id: u64, reply: CdpCallReply) {
        let matched = {
            let mut guard = self.pending.lock().unwrap();
            match guard.get(&request_id) {
                Some((expected_view_id, _)) if *expected_view_id == reply.view_id => {
                    guard.remove(&request_id).map(|(_, tx)| tx)
                }
                _ => None,
            }
        };
        if let Some(tx) = matched {
            let _ = tx.try_send(reply);
        }
    }

    /// Fail all pending CDP requests bound to `view_id` (e.g. tab closed or helper exited).
    pub fn fail_view(&self, view_id: u64, reason: &str) {
        self.events
            .lock()
            .unwrap()
            .retain(|_, s| s.view_id != view_id);
        let waiters: Vec<mpsc::SyncSender<CdpCallReply>> = {
            let mut guard = self.pending.lock().unwrap();
            let ids: Vec<u64> = guard
                .iter()
                .filter(|(_, (vid, _))| *vid == view_id)
                .map(|(&id, _)| id)
                .collect();
            ids.into_iter()
                .filter_map(|id| guard.remove(&id).map(|(_, tx)| tx))
                .collect()
        };
        for tx in waiters {
            let _ = tx.try_send(CdpCallReply {
                view_id,
                ok: false,
                result: Value::Null,
                error: Some(reason.to_owned()),
            });
        }
    }

    /// Immediately fail every in-flight CDP request across all views (e.g. helper host disconnect).
    pub fn fail_all_pending(&self, reason: &str) {
        self.events.lock().unwrap().clear();
        let drained: Vec<(u64, mpsc::SyncSender<CdpCallReply>)> = {
            let mut guard = self.pending.lock().unwrap();
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for (view_id, tx) in drained {
            let _ = tx.try_send(CdpCallReply {
                view_id,
                ok: false,
                result: Value::Null,
                error: Some(reason.to_owned()),
            });
        }
    }
}

/// Metadata snapshot of a live target tab captured on the GPUI thread before spawning an automation worker.
#[derive(Clone, Debug)]
pub struct LiveTabTarget {
    pub tab_id: String,
    pub view_id: u64,
    pub url: String,
    pub title: String,
    pub document_revision: u64,
    pub is_private: bool,
    pub profile_name: String,
}

/// DOM snapshots and action probes share one document-scoped identity table.
const LIVE_DOM_PROBE_JS: &str = include_str!("live_dom_probe.js");
const CONTROL_STATE_JS: &str = include_str!("control_state.js");
const LIVE_READ_TEXT_JS: &str = include_str!("live_read_text.js");
const LIVE_SELECT_OPTION_JS: &str = include_str!("live_select_option.js");

/// Defense-in-depth Rust-side redaction for rendered text read by external clients.
fn line_has_inline_secret(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("bearer ")
        || lower.contains("authorization:")
        || lower.contains("cookie:")
        || lower.contains("set-cookie:")
        || lower.contains("-----begin ")
        || lower.contains("private key-----")
        || lower.contains("omap_")
        || lower.contains("omag_")
        || lower.contains("omal_")
        || lower.contains("ghp_")
        || lower.contains("github_pat_")
        || lower.contains("sk-live-")
        || lower.contains("sk-proj-")
        || lower.contains("password=")
        || lower.contains("passwd=")
        || lower.contains("api_key=")
        || lower.contains("apikey=")
        || lower.contains("secret=")
        || lower.contains("access_token=")
        || lower.contains("refresh_token=")
        || lower.contains("id_token=")
}

fn redact_rendered_text(raw: &str) -> (String, usize) {
    let mut redacted = 0usize;
    let mut in_pem = false;
    let mut out = Vec::new();
    for line in raw.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("-----begin ") && lower.contains("private key") {
            in_pem = true;
            redacted += 1;
            out.push("[REDACTED PRIVATE KEY]".to_owned());
            continue;
        }
        if in_pem {
            if lower.contains("-----end ") {
                in_pem = false;
            }
            continue;
        }
        if line_has_inline_secret(line) {
            redacted += 1;
            out.push("[REDACTED]".to_owned());
        } else {
            out.push(line.to_owned());
        }
    }
    (out.join("\n"), redacted)
}

fn redact_json_strings(val: &mut Value, redacted_count: &mut usize) {
    match val {
        Value::String(s) => {
            let (clean, n) = redact_rendered_text(s);
            if n > 0 {
                *redacted_count += n;
                *s = clean;
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json_strings(item, redacted_count);
            }
        }
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if k == "url"
                    && let Some(raw_url) = v.as_str()
                {
                    *v = Value::String(redact_url_origin_path(raw_url));
                    continue;
                }
                redact_json_strings(v, redacted_count);
            }
        }
        _ => {}
    }
}

/// Parsed raw DOM node entry emitted by [`LIVE_DOM_PROBE_JS`].
#[derive(Clone, Debug, serde::Deserialize)]
struct RawDomNode {
    #[serde(default)]
    ref_id: Option<String>,
    node_id: String,
    #[serde(default)]
    frame_id: Option<String>,
    #[serde(default)]
    frame_url: Option<String>,
    role: String,
    name: String,
    tag: String,
    text: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default)]
    placeholder: Option<String>,
    #[serde(default)]
    test_id: Option<String>,
    #[serde(default)]
    in_shadow_dom: bool,
    #[serde(default)]
    depth: usize,
    #[serde(default = "default_true")]
    attached: bool,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    checked: Option<bool>,
    #[serde(flatten)]
    state: omasium_automation::ControlState,
    #[serde(default)]
    bbox: Option<BoundingBox>,
    #[serde(default)]
    visibility: ComputedVisibility,
}

const fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
struct InaccessibleFrameHint {
    #[serde(default)]
    #[allow(dead_code)]
    tag: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    src: String,
    #[serde(default)]
    offset_x: f64,
    #[serde(default)]
    offset_y: f64,
    #[serde(default)]
    #[allow(dead_code)]
    width: f64,
    #[serde(default)]
    #[allow(dead_code)]
    height: f64,
    #[serde(default)]
    depth: usize,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct RawDomProbePayload {
    #[serde(default)]
    total: usize,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    nodes: Vec<RawDomNode>,
    #[serde(default)]
    inaccessible_frames: Vec<InaccessibleFrameHint>,
}

/// Discovered cross-origin child frame reachable via CDP isolated world or OOPIF session.
#[derive(Clone, Debug)]
struct ChildFrameContext {
    frame_id: String,
    ref_prefix: String,
    url: String,
    title_or_name: String,
    session_id: Option<String>,
    context_id: Option<i64>,
    offset_x: f64,
    offset_y: f64,
    depth: usize,
}

const MAX_CROSS_ORIGIN_FRAMES: usize = 8;
const FRAME_NODE_PREFIX: &str = "f:";
const POINTER_MOVE_TIMEOUT: Duration = Duration::from_millis(1_200);
const POINTER_PRESS_TIMEOUT: Duration = Duration::from_millis(1_500);
const POINTER_RELEASE_TIMEOUT: Duration = Duration::from_millis(2_000);

fn qualify_frame_node_id(frame_id: &str, inner_id: &str) -> String {
    format!("{FRAME_NODE_PREFIX}{frame_id}:{inner_id}")
}

fn split_frame_node_id(node_id: &str) -> Option<(&str, &str)> {
    let rest = node_id.strip_prefix(FRAME_NODE_PREFIX)?;
    rest.split_once(':')
}

fn parse_origin_host_path(url: &str) -> Option<(String, String, String)> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or(host_port)
            .trim_start_matches('[')
            .to_ascii_lowercase()
    } else {
        host_port
            .split(':')
            .next()
            .unwrap_or(host_port)
            .to_ascii_lowercase()
    };
    if host.is_empty() {
        return None;
    }
    let origin = format!("{scheme}://{}", host_port.to_ascii_lowercase());
    let path = rest[authority_end..]
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    Some((origin, host, path))
}

fn origins_match(url_a: &str, url_b: &str) -> bool {
    match (parse_origin_host_path(url_a), parse_origin_host_path(url_b)) {
        (Some((orig_a, _, _)), Some((orig_b, _, _))) => orig_a == orig_b,
        _ => false,
    }
}

/// Strictly block third-party CAPTCHA, anti-bot challenge, and payment frames from
/// cross-origin DOM probing or automation.
fn is_blocked_third_party_frame_url(url: &str) -> bool {
    let Some((_, host, path)) = parse_origin_host_path(url) else {
        return true;
    };
    let host_matches = |domain: &str| host == domain || host.ends_with(&format!(".{domain}"));
    host == "challenges.cloudflare.com"
        || host == "turnstile.cloudflare.com"
        || host_matches("hcaptcha.com")
        || host_matches("recaptcha.net")
        || (host_matches("google.com") && path.starts_with("/recaptcha"))
        || (host_matches("gstatic.com") && path.starts_with("/recaptcha"))
        || host == "js.stripe.com"
        || host == "checkout.stripe.com"
        || host == "hooks.stripe.com"
        || host == "m.stripe.network"
        || host_matches("paypal.com")
        || host_matches("braintreegateway.com")
        || host_matches("adyen.com")
}

fn collect_cdp_child_frames(
    node: &Value,
    is_root: bool,
    depth: usize,
    out: &mut Vec<(String, String, String, usize)>,
) {
    if !is_root
        && let Some(frame) = node.get("frame")
        && let Some(fid) = frame
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        let url = frame
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let name = frame
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        out.push((fid.to_owned(), url, name, depth));
    }
    if let Some(children) = node.get("childFrames").and_then(Value::as_array) {
        for child in children {
            collect_cdp_child_frames(child, false, (depth + 1).min(8), out);
        }
    }
}

fn is_cdp_timeout_error(err: &str) -> bool {
    err.to_ascii_lowercase().contains("timed out")
}

/// JavaScript probe executed over internal CEF CDP `Runtime.evaluate` after
/// `Page.navigate` to read the real committed URL, title, readyState, and HTTP status.
const NAV_COMMIT_PROBE_JS: &str = r#"(function() {
  const nav = (typeof performance !== 'undefined' && performance.getEntriesByType)
    ? performance.getEntriesByType('navigation')[0]
    : null;
  const status = nav && typeof nav.responseStatus === 'number' && Number.isFinite(nav.responseStatus)
    ? Math.trunc(nav.responseStatus)
    : 0;
  return JSON.stringify({
    readyState: document.readyState || '',
    href: location.href || '',
    title: document.title || '',
    responseStatus: status
  });
})()"#;

const NAV_COMMIT_TIMEOUT: Duration = Duration::from_secs(5);
const NAV_COMMIT_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct NavCommitProbe {
    #[serde(default)]
    ready_state: String,
    #[serde(default)]
    href: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    response_status: Value,
}

fn parse_http_status(val: &Value) -> u16 {
    let raw = val.as_u64().or_else(|| {
        val.as_f64()
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| f as u64)
    });
    raw.and_then(|n| u16::try_from(n).ok()).unwrap_or(0)
}

fn urls_equivalent_for_nav(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// Live `omasium_automation::PageBackend` executing against a real visible CEF tab
/// via in-process `HostCommand::ExecuteCdp` → `HelperExtensionEvent::CdpResponse`.
pub struct LiveCdpPageBackend<S: HostCommandSender = HostSender> {
    bridge: Arc<LiveCdpBridge>,
    sender: S,
    target: LiveTabTarget,
    subscriptions: std::collections::BTreeSet<u64>,
    last_snapshot: Option<AriaSnapshot>,
    child_frames: Vec<ChildFrameContext>,
    frames_discovered: bool,
    attached_sessions: Vec<String>,
    last_click_used_fallback: bool,
}

impl<S: HostCommandSender> Drop for LiveCdpPageBackend<S> {
    fn drop(&mut self) {
        if let Ok(mut events) = self.bridge.events.lock() {
            for id in &self.subscriptions {
                events.remove(id);
            }
        }
        // Detach any flattened OOPIF DevTools sessions without blocking teardown.
        for sid in self.attached_sessions.drain(..) {
            let request_id = self.bridge.next_request_id.fetch_add(1, Ordering::Relaxed);
            self.sender.send_host_command(&HostCommand::ExecuteCdp {
                view_id: self.target.view_id,
                request_id,
                method: "Target.detachFromTarget".to_owned(),
                params: json!({ "sessionId": sid }),
                session_id: None,
            });
        }
    }
}

impl LiveCdpPageBackend<HostSender> {
    pub fn new(bridge: Arc<LiveCdpBridge>, sender: HostSender, target: LiveTabTarget) -> Self {
        Self::with_sender(bridge, sender, target)
    }
}

impl<S: HostCommandSender> LiveCdpPageBackend<S> {
    pub fn with_sender(bridge: Arc<LiveCdpBridge>, sender: S, target: LiveTabTarget) -> Self {
        Self {
            bridge,
            sender,
            target,
            subscriptions: Default::default(),
            last_snapshot: None,
            child_frames: Vec::new(),
            frames_discovered: false,
            attached_sessions: Vec::new(),
            last_click_used_fallback: false,
        }
    }

    #[cfg(test)]
    fn target(&self) -> &LiveTabTarget {
        &self.target
    }

    fn check_tab(&self, tab_id: &str) -> Result<(), AutomationError> {
        if tab_id == self.target.tab_id || tab_id == "current" {
            Ok(())
        } else {
            Err(AutomationError::UnknownTab(tab_id.to_owned()))
        }
    }

    fn cdp_eval_value(&self, expression: &str) -> Result<Value, AutomationError> {
        self.cdp_eval_in_frame(None, expression, false)
    }

    fn cdp_eval_in_frame(
        &self,
        frame: Option<&ChildFrameContext>,
        expression: &str,
        user_gesture: bool,
    ) -> Result<Value, AutomationError> {
        let mut params = json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": false,
            "silent": true,
        });
        if user_gesture {
            params["userGesture"] = json!(true);
        }
        if let Some(ctx_id) = frame.and_then(|f| f.context_id) {
            params["contextId"] = json!(ctx_id);
        }
        let session_id = frame.and_then(|f| f.session_id.as_deref());
        let reply = self
            .bridge
            .call(
                &self.sender,
                self.target.view_id,
                "Runtime.evaluate",
                params,
                session_id,
                Duration::from_secs(4),
            )
            .map_err(AutomationError::Io)?;

        if let Some(exc) = reply.get("exceptionDetails") {
            let desc = exc
                .pointer("/exception/description")
                .or_else(|| exc.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("JS evaluation threw an exception");
            return Err(AutomationError::Io(desc.to_owned()));
        }
        Ok(reply
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn resolve_frame_and_inner<'a>(
        &'a self,
        node_id: &'a str,
    ) -> Result<(Option<&'a ChildFrameContext>, &'a str), AutomationError> {
        if let Some((frame_id, inner_id)) = split_frame_node_id(node_id) {
            let ctx = self
                .child_frames
                .iter()
                .find(|f| f.frame_id == frame_id)
                .ok_or_else(|| AutomationError::NotFound {
                    locator: node_id.to_owned(),
                })?;
            Ok((Some(ctx), inner_id))
        } else {
            Ok((None, node_id))
        }
    }

    fn ensure_cross_origin_frames(&mut self, main_url: &str, hints: &[InaccessibleFrameHint]) {
        if self.frames_discovered {
            return;
        }
        self.frames_discovered = true;

        let Ok(ft_reply) = self.bridge.call(
            &self.sender,
            self.target.view_id,
            "Page.getFrameTree",
            json!({}),
            None,
            Duration::from_secs(2),
        ) else {
            return;
        };

        let mut raw_frames = Vec::new();
        if let Some(root) = ft_reply.get("frameTree") {
            collect_cdp_child_frames(root, true, 0, &mut raw_frames);
        }

        let effective_main = if main_url.is_empty() {
            self.target.url.as_str()
        } else {
            main_url
        };
        let mut oopif_targets: Option<Vec<(String, String)>> = None;
        let mut used_hints = vec![false; hints.len()];

        for (frame_id, url, name, tree_depth) in raw_frames {
            if self.child_frames.len() >= MAX_CROSS_ORIGIN_FRAMES {
                break;
            }
            if url.is_empty()
                || url.eq_ignore_ascii_case("about:blank")
                || url.eq_ignore_ascii_case("about:srcdoc")
                || origins_match(effective_main, &url)
                || is_blocked_third_party_frame_url(&url)
            {
                continue;
            }

            // Match geometry hint from main-frame DOM probe (exact URL -> name -> origin -> positional).
            let matched_hint_idx = hints
                .iter()
                .enumerate()
                .find(|(idx, h)| !used_hints[*idx] && !h.src.is_empty() && h.src == url)
                .or_else(|| {
                    if name.is_empty() {
                        None
                    } else {
                        hints.iter().enumerate().find(|(idx, h)| {
                            !used_hints[*idx] && !h.name.is_empty() && h.name == name
                        })
                    }
                })
                .or_else(|| {
                    hints.iter().enumerate().find(|(idx, h)| {
                        !used_hints[*idx] && !h.src.is_empty() && origins_match(&h.src, &url)
                    })
                })
                .or_else(|| hints.iter().enumerate().find(|(idx, _)| !used_hints[*idx]))
                .map(|(idx, _)| idx);

            let (offset_x, offset_y, depth, hint_title) = if let Some(idx) = matched_hint_idx {
                used_hints[idx] = true;
                let h = &hints[idx];
                (
                    h.offset_x,
                    h.offset_y,
                    h.depth.max(tree_depth).min(8),
                    if !h.title.is_empty() {
                        h.title.clone()
                    } else {
                        h.name.clone()
                    },
                )
            } else {
                (0.0, 0.0, tree_depth.min(8), String::new())
            };

            let title_or_name = if !hint_title.is_empty() {
                hint_title
            } else if !name.is_empty() {
                name.clone()
            } else {
                redact_url_origin(&url)
            };

            // 1. Try creating an isolated world on the main DevTools target (fast path for in-process frames).
            let mut context_id = None;
            let mut session_id = None;
            if let Ok(world_reply) = self.bridge.call(
                &self.sender,
                self.target.view_id,
                "Page.createIsolatedWorld",
                json!({
                    "frameId": frame_id,
                    "worldName": "omasium-automation",
                    "grantUniveralAccess": false
                }),
                None,
                Duration::from_millis(1_500),
            ) && let Some(cid) = world_reply
                .get("executionContextId")
                .and_then(Value::as_i64)
            {
                context_id = Some(cid);
            }

            // 2. Fallback for Chromium OOPIFs: attach via flattened Target.attachToTarget.
            if context_id.is_none() {
                let targets = oopif_targets.get_or_insert_with(|| {
                    self.bridge
                        .call(
                            &self.sender,
                            self.target.view_id,
                            "Target.getTargets",
                            json!({}),
                            None,
                            Duration::from_millis(1_500),
                        )
                        .ok()
                        .and_then(|v| v.get("targetInfos").and_then(Value::as_array).cloned())
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|info| {
                            if info.get("type").and_then(Value::as_str) != Some("iframe") {
                                return None;
                            }
                            let tid = info.get("targetId").and_then(Value::as_str)?.to_owned();
                            let turl = info
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            Some((tid, turl))
                        })
                        .collect()
                });
                let target_id = targets
                    .iter()
                    .find(|(tid, _)| tid == &frame_id)
                    .or_else(|| targets.iter().find(|(_, turl)| turl == &url))
                    .map(|(tid, _)| tid.clone());
                if let Some(tid) = target_id
                    && let Ok(attach_reply) = self.bridge.call(
                        &self.sender,
                        self.target.view_id,
                        "Target.attachToTarget",
                        json!({ "targetId": tid, "flatten": true }),
                        None,
                        Duration::from_millis(1_500),
                    )
                    && let Some(sid) = attach_reply
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                {
                    self.attached_sessions.push(sid.to_owned());
                    session_id = Some(sid.to_owned());
                }
            }

            if context_id.is_some() || session_id.is_some() {
                let ref_prefix = format!("f{}", self.child_frames.len() + 1);
                self.child_frames.push(ChildFrameContext {
                    frame_id,
                    ref_prefix,
                    url,
                    title_or_name,
                    session_id,
                    context_id,
                    offset_x,
                    offset_y,
                    depth,
                });
            }
        }
    }

    fn probe_dom_in_frame(
        &self,
        frame: Option<&ChildFrameContext>,
        options: &Value,
    ) -> Result<RawDomProbePayload, AutomationError> {
        let val = self.cdp_eval_in_frame(
            frame,
            &format!("{LIVE_DOM_PROBE_JS}({options}, {CONTROL_STATE_JS})"),
            false,
        )?;
        let raw = val
            .as_str()
            .ok_or_else(|| AutomationError::Io("DOM probe did not return JSON".into()))?;
        let payload: RawDomProbePayload = serde_json::from_str(raw)
            .map_err(|e| AutomationError::Io(format!("DOM probe JSON parse failed: {e}")))?;
        if let Some(reason) = payload.error {
            return Err(AutomationError::InvalidLocator(reason));
        }
        Ok(payload)
    }

    fn probe_dom(&mut self, options: Value) -> Result<RawDomProbePayload, AutomationError> {
        let mut main_payload = self.probe_dom_in_frame(None, &options)?;
        let ref_targets_child = options
            .get("ref")
            .and_then(Value::as_str)
            .is_some_and(|r| r.starts_with("@f"));
        if !main_payload.inaccessible_frames.is_empty() || ref_targets_child {
            let main_url = main_payload.url.clone();
            let hints = main_payload.inaccessible_frames.clone();
            self.ensure_cross_origin_frames(&main_url, &hints);
        }

        if !self.child_frames.is_empty() {
            let is_snapshot = options.get("mode").and_then(Value::as_str) == Some("snapshot");
            let req_offset = options.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let req_limit = options.get("limit").and_then(Value::as_u64).unwrap_or(2048) as usize;
            let mut running_total = main_payload.total;
            let frames = self.child_frames.clone();

            for cf in &frames {
                if let Some(wanted_ref) = options.get("ref").and_then(Value::as_str) {
                    let expected_prefix = format!("@{}e", cf.ref_prefix);
                    if !wanted_ref.starts_with(&expected_prefix) {
                        continue;
                    }
                }
                let mut child_opts = options.clone();
                if let Some(obj) = child_opts.as_object_mut() {
                    obj.insert("refPrefix".to_owned(), json!(cf.ref_prefix));
                    obj.insert("frameId".to_owned(), json!(cf.frame_id));
                    if is_snapshot {
                        let child_offset = req_offset.saturating_sub(running_total);
                        let child_limit = req_limit.saturating_sub(main_payload.nodes.len());
                        obj.insert("offset".to_owned(), json!(child_offset));
                        obj.insert("limit".to_owned(), json!(child_limit));
                    }
                }
                let Ok(child_payload) = self.probe_dom_in_frame(Some(cf), &child_opts) else {
                    continue;
                };
                running_total = running_total.saturating_add(child_payload.total);
                for mut node in child_payload.nodes {
                    node.node_id = qualify_frame_node_id(&cf.frame_id, &node.node_id);
                    node.frame_id = Some(cf.frame_id.clone());
                    node.frame_url = Some(if child_payload.url.is_empty() {
                        cf.url.clone()
                    } else {
                        child_payload.url.clone()
                    });
                    node.depth = node.depth.saturating_add(cf.depth).min(8);
                    if let Some(bbox) = node.bbox.as_mut() {
                        bbox.x += cf.offset_x;
                        bbox.y += cf.offset_y;
                    }
                    main_payload.nodes.push(node);
                }
            }
            main_payload.total = running_total;
        }

        Ok(main_payload)
    }

    fn probe_css_selector(&mut self, selector: &str) -> Result<Vec<ElementProbe>, AutomationError> {
        let data = self.probe_dom(json!({"mode":"css","selector":selector}))?;
        Ok(data
            .nodes
            .iter()
            .map(|n| raw_node_to_probe(n, &data.url, self.target.document_revision, None))
            .collect())
    }

    fn is_document_hidden(&self, frame: Option<&ChildFrameContext>) -> bool {
        self.cdp_eval_in_frame(frame, "Boolean(document.hidden)", false)
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    /// Trusted DOM pointer + `el.click()` fallback executed with `Runtime.evaluate(userGesture: true)`
    /// strictly AFTER `ActionabilityEngine` verifies the element is attached, visible, stable,
    /// unobscured, and enabled. Prevents `Input.dispatchMouseEvent` compositor timeouts when
    /// Omasium is on an inactive workspace/Space or automating a background tab.
    fn dispatch_dom_activation_fallback(
        &self,
        frame: Option<&ChildFrameContext>,
        inner_node_id: &str,
        point: (f64, f64),
    ) -> Result<(), AutomationError> {
        let find = Self::find_element_script(inner_node_id);
        let (local_x, local_y) = match frame {
            Some(cf) => (point.0 - cf.offset_x, point.1 - cf.offset_y),
            None => point,
        };
        let js = format!(
            r#"(function(cx, cy) {{
              {find}
              if (!el || !el.isConnected) return JSON.stringify({{ ok: false, reason: 'Target element is detached' }});
              if (el.matches(':disabled') || el.closest('[inert],[aria-disabled="true"]')) {{
                return JSON.stringify({{ ok: false, reason: 'Target element is disabled' }});
              }}
              const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
              const r = el.getBoundingClientRect();
              const lx = r.width > 0 ? r.left + r.width / 2 : cx;
              const ly = r.height > 0 ? r.top + r.height / 2 : cy;
              try {{ win.focus && win.focus(); }} catch (_) {{}}
              try {{ if (typeof el.focus === 'function') el.focus({{ preventScroll: true }}); }} catch (_) {{}}
              const base = {{
                bubbles: true,
                cancelable: true,
                composed: true,
                view: win,
                clientX: lx,
                clientY: ly,
                button: 0,
                buttons: 1,
                detail: 1
              }};
              try {{
                if (typeof win.PointerEvent === 'function') {{
                  el.dispatchEvent(new win.PointerEvent('pointerover', Object.assign({{}}, base, {{ pointerId: 1, pointerType: 'mouse', isPrimary: true, buttons: 0 }})));
                  el.dispatchEvent(new win.PointerEvent('pointerenter', Object.assign({{}}, base, {{ bubbles: false, pointerId: 1, pointerType: 'mouse', isPrimary: true, buttons: 0 }})));
                }}
                el.dispatchEvent(new win.MouseEvent('mouseover', Object.assign({{}}, base, {{ buttons: 0 }})));
                if (typeof win.PointerEvent === 'function') {{
                  el.dispatchEvent(new win.PointerEvent('pointerdown', Object.assign({{}}, base, {{ pointerId: 1, pointerType: 'mouse', isPrimary: true }})));
                }}
                el.dispatchEvent(new win.MouseEvent('mousedown', base));
                if (typeof win.PointerEvent === 'function') {{
                  el.dispatchEvent(new win.PointerEvent('pointerup', Object.assign({{}}, base, {{ pointerId: 1, pointerType: 'mouse', isPrimary: true, buttons: 0 }})));
                }}
                el.dispatchEvent(new win.MouseEvent('mouseup', Object.assign({{}}, base, {{ buttons: 0 }})));
              }} catch (_) {{}}
              if (typeof el.click === 'function') {{
                el.click();
              }} else {{
                el.dispatchEvent(new win.MouseEvent('click', Object.assign({{}}, base, {{ buttons: 0 }})));
              }}
              return JSON.stringify({{ ok: true }});
            }})({local_x}, {local_y})"#
        );
        let val = self.cdp_eval_in_frame(frame, &js, true)?;
        let raw = val.as_str().ok_or_else(|| {
            AutomationError::Io("DOM activation fallback did not return JSON".into())
        })?;
        let parsed: Value = serde_json::from_str(raw).map_err(|e| {
            AutomationError::Io(format!("DOM activation fallback JSON parse failed: {e}"))
        })?;
        if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            let reason = parsed
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("DOM activation fallback failed");
            return Err(AutomationError::Io(reason.to_owned()));
        }
        Ok(())
    }

    fn dispatch_dom_hover_fallback(
        &self,
        frame: Option<&ChildFrameContext>,
        inner_node_id: &str,
        point: (f64, f64),
    ) -> Result<(), AutomationError> {
        let find = Self::find_element_script(inner_node_id);
        let (local_x, local_y) = match frame {
            Some(cf) => (point.0 - cf.offset_x, point.1 - cf.offset_y),
            None => point,
        };
        let js = format!(
            r#"(function(cx, cy) {{
              {find}
              if (!el || !el.isConnected) return false;
              const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
              const r = el.getBoundingClientRect();
              const lx = r.width > 0 ? r.left + r.width / 2 : cx;
              const ly = r.height > 0 ? r.top + r.height / 2 : cy;
              const base = {{ bubbles: true, cancelable: true, composed: true, view: win, clientX: lx, clientY: ly, buttons: 0 }};
              try {{
                if (typeof win.PointerEvent === 'function') {{
                  el.dispatchEvent(new win.PointerEvent('pointerover', Object.assign({{}}, base, {{ pointerId: 1, pointerType: 'mouse', isPrimary: true }})));
                  el.dispatchEvent(new win.PointerEvent('pointerenter', Object.assign({{}}, base, {{ bubbles: false, pointerId: 1, pointerType: 'mouse', isPrimary: true }})));
                }}
                el.dispatchEvent(new win.MouseEvent('mouseover', base));
                el.dispatchEvent(new win.MouseEvent('mousemove', base));
              }} catch (_) {{}}
              return true;
            }})({local_x}, {local_y})"#
        );
        if self.cdp_eval_in_frame(frame, &js, false)?.as_bool() != Some(true) {
            return Err(AutomationError::NotFound {
                locator: inner_node_id.to_owned(),
            });
        }
        Ok(())
    }

    fn goto_with_deadline(
        &mut self,
        tab_id: &str,
        url: &str,
        commit_timeout: Duration,
        poll_interval: Duration,
    ) -> Result<NavigationResult, AutomationError> {
        self.check_tab(tab_id)?;
        let nav_reply = self
            .bridge
            .call(
                &self.sender,
                self.target.view_id,
                "Page.navigate",
                json!({ "url": url }),
                None,
                Duration::from_secs(5),
            )
            .map_err(AutomationError::Io)?;

        if let Some(error_text) = nav_reply
            .get("errorText")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Err(AutomationError::Io(format!(
                "navigation failed: {error_text}"
            )));
        }

        let start = Instant::now();
        let deadline = start + commit_timeout;
        let prev_url = self.target.url.clone();
        let expected_same_url = urls_equivalent_for_nav(&prev_url, url);
        let mut last_ready_sample: Option<NavCommitProbe> = None;
        let mut last_reason;

        loop {
            match self.cdp_eval_value(NAV_COMMIT_PROBE_JS) {
                Ok(Value::String(raw)) => match serde_json::from_str::<NavCommitProbe>(&raw) {
                    Ok(probe) => {
                        let is_ready =
                            matches!(probe.ready_state.as_str(), "interactive" | "complete");
                        if is_ready && !probe.href.is_empty() {
                            let href_changed = probe.href != prev_url;
                            let matches_requested = urls_equivalent_for_nav(&probe.href, url);
                            if expected_same_url || href_changed || matches_requested {
                                return Ok(self.commit_navigation(probe));
                            }
                            last_reason = format!(
                                "waiting for navigation away from previous URL '{}'",
                                probe.href
                            );
                            last_ready_sample = Some(probe);
                        } else {
                            last_reason = format!(
                                "readyState='{}', href='{}'",
                                probe.ready_state, probe.href
                            );
                        }
                    }
                    Err(e) => {
                        last_reason = format!("navigation probe JSON parse failed: {e}");
                    }
                },
                Ok(_) => {
                    last_reason = "navigation probe did not return JSON string".to_owned();
                }
                Err(err) => {
                    last_reason = err.to_string();
                }
            }

            if Instant::now() >= deadline {
                if let Some(probe) = last_ready_sample {
                    return Ok(self.commit_navigation(probe));
                }
                return Err(AutomationError::Timeout {
                    operation: format!("page.goto({url})"),
                    failing_check: None,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    last_reason,
                });
            }
            std::thread::sleep(poll_interval);
        }
    }

    fn commit_navigation(&mut self, probe: NavCommitProbe) -> NavigationResult {
        let http_status = parse_http_status(&probe.response_status);
        self.target.url = probe.href;
        self.target.title = probe.title;
        self.target.document_revision = self.target.document_revision.saturating_add(1);
        self.last_snapshot = None;
        self.child_frames.clear();
        self.frames_discovered = false;
        NavigationResult {
            tab_id: self.target.tab_id.clone(),
            url: self.target.url.clone(),
            title: self.target.title.clone(),
            document_revision: self.target.document_revision,
            http_status,
        }
    }

    fn resolve_segments_scoped(
        &mut self,
        tab_id: &str,
        segments: &[LocatorSegment],
        initial_parents: Option<&[String]>,
        dom_cache: &mut Option<RawDomProbePayload>,
    ) -> Result<Vec<ElementProbe>, AutomationError> {
        let mut current_parents: Option<Vec<String>> = initial_parents.map(|p| p.to_vec());
        let mut current_probes: Vec<ElementProbe> = Vec::new();

        for seg in segments {
            if let Some(parents) = &current_parents
                && parents.is_empty()
            {
                return Ok(Vec::new());
            }

            let mut candidates = match &seg.atom {
                SelectorAtom::Css { selector } => self.probe_css_selector(selector)?,
                _ => {
                    if dom_cache.is_none() {
                        *dom_cache = Some(self.probe_dom(json!({}))?);
                    }
                    let payload = dom_cache.as_ref().expect("dom_cache populated");
                    match_segment_atom_against_nodes(
                        seg,
                        &payload.nodes,
                        &payload.url,
                        self.target.document_revision,
                        self.last_snapshot.as_ref(),
                    )?
                }
            };

            if let Some(parents) = &current_parents {
                candidates.retain(|cand| {
                    parents.iter().any(|parent_id| {
                        self.is_descendant_or_self(tab_id, &cand.frame_id, parent_id, &cand.node_id)
                    })
                });
            }

            for filter in &seg.filters {
                if let Some(m) = &filter.has_text {
                    let mut next = Vec::new();
                    for probe in candidates {
                        if m.matches(&probe.text)? || m.matches(&probe.name)? {
                            next.push(probe);
                        }
                    }
                    candidates = next;
                }
                if let Some(m) = &filter.has_not_text {
                    let mut next = Vec::new();
                    for probe in candidates {
                        if !m.matches(&probe.text)? && !m.matches(&probe.name)? {
                            next.push(probe);
                        }
                    }
                    candidates = next;
                }
                if let Some(sub_loc) = &filter.has_locator {
                    let mut next = Vec::new();
                    for probe in candidates {
                        let sub = self.resolve_segments_scoped(
                            tab_id,
                            &sub_loc.segments,
                            Some(std::slice::from_ref(&probe.node_id)),
                            dom_cache,
                        )?;
                        if !sub.is_empty() {
                            next.push(probe);
                        }
                    }
                    candidates = next;
                }
                if let Some(sub_loc) = &filter.has_not_locator {
                    let mut next = Vec::new();
                    for probe in candidates {
                        let sub = self.resolve_segments_scoped(
                            tab_id,
                            &sub_loc.segments,
                            Some(std::slice::from_ref(&probe.node_id)),
                            dom_cache,
                        )?;
                        if sub.is_empty() {
                            next.push(probe);
                        }
                    }
                    candidates = next;
                }
            }

            if let Some(nth) = seg.nth {
                candidates = nth.select(candidates);
            }

            current_parents = Some(candidates.iter().map(|p| p.node_id.clone()).collect());
            current_probes = candidates;
        }

        Ok(current_probes)
    }

    /// Focus the actual editor, including comboboxes where the role is on
    /// the wrapper. Keep selections and scroll position intact for key presses.
    fn editor_script(node_id: &str) -> String {
        let find = Self::find_element_script(node_id);
        format!(
            r#"{find}
            if (!el?.isConnected) return false;
            const editors = el.matches('[role="combobox"]:not(input,textarea)')
                ? [...el.querySelectorAll('input:not([type="hidden"]),textarea')].filter(n => n.checkVisibility())
                : [];
            if (editors.length > 1) return false;
            const field = editors[0] || el;
            if (field.matches(':disabled,[inert],[aria-disabled="true"]')) return false;
            try {{ field.ownerDocument?.defaultView?.focus?.(); }} catch (_) {{}}
            if (field.getRootNode().activeElement !== field) field.focus({{preventScroll:true}});
            if (!field.isConnected || (field.getRootNode().activeElement !== field && field.ownerDocument?.activeElement !== field)) return false;"#
        )
    }

    fn find_element_script(node_id: &str) -> String {
        let id_json = serde_json::to_string(node_id).unwrap_or_else(|_| "\"\"".to_owned());
        format!(
            "const el = document[Symbol.for('omasium.liveDom.v1')]?.byId.get({id_json})?.deref();"
        )
    }
}

fn is_labelable_control_node(n: &RawDomNode) -> bool {
    matches!(
        n.role.as_str(),
        "textbox"
            | "searchbox"
            | "combobox"
            | "checkbox"
            | "radio"
            | "switch"
            | "spinbutton"
            | "slider"
            | "listbox"
            | "button"
            | "menuitem"
            | "option"
    ) || matches!(
        n.tag.as_str(),
        "input" | "textarea" | "select" | "button" | "meter" | "output" | "progress"
    )
}

fn raw_node_to_probe(
    n: &RawDomNode,
    frame_url: &str,
    document_revision: u64,
    ref_id: Option<String>,
) -> ElementProbe {
    ElementProbe {
        node_id: n.node_id.clone(),
        frame_id: n.frame_id.clone().unwrap_or_else(|| "main".to_owned()),
        frame_url: Some(n.frame_url.as_deref().unwrap_or(frame_url).to_owned()),
        document_revision,
        ref_id,
        role: n.role.clone(),
        name: n.name.clone(),
        tag: n.tag.clone(),
        text: n.text.clone(),
        value: n.value.clone(),
        in_shadow_dom: n.in_shadow_dom,
        attached: n.attached,
        bounding_box: n.bbox,
        visibility: n.visibility,
        disabled: n.disabled,
        checked: n.checked,
    }
}

fn locator_needs_dom_probe(segments: &[LocatorSegment]) -> bool {
    segments.iter().any(|seg| {
        !matches!(seg.atom, SelectorAtom::Css { .. })
            || seg.filters.iter().any(|f| {
                f.has_locator
                    .as_deref()
                    .is_some_and(|l| locator_needs_dom_probe(&l.segments))
                    || f.has_not_locator
                        .as_deref()
                        .is_some_and(|l| locator_needs_dom_probe(&l.segments))
            })
    })
}

fn match_segment_atom_against_nodes(
    seg: &LocatorSegment,
    nodes: &[RawDomNode],
    frame_url: &str,
    document_revision: u64,
    snapshot: Option<&AriaSnapshot>,
) -> Result<Vec<ElementProbe>, AutomationError> {
    let matched: Vec<ElementProbe> = match &seg.atom {
        SelectorAtom::SnapshotRef {
            ref_id,
            bound_revision,
        } => {
            if let Some(expected) = bound_revision
                && *expected != document_revision
            {
                return Err(AutomationError::StaleSnapshotRef {
                    ref_id: ref_id.clone(),
                    expected_revision: *expected,
                    current_revision: document_revision,
                });
            }
            let canonical = normalize_snapshot_ref(ref_id)?;
            // New CLI processes have no worker-local snapshot. Resolve only the
            // renderer-issued reference, never a raw DOM ordinal.
            let bound =
                snapshot.and_then(|snap| snap.resolve_ref(&canonical, document_revision).ok());
            nodes
                .iter()
                .filter(|n| {
                    bound.map_or_else(
                        || n.ref_id.as_deref() == Some(canonical.as_str()),
                        |saved| n.node_id == saved.node_id,
                    )
                })
                .map(|n| {
                    raw_node_to_probe(n, frame_url, document_revision, Some(canonical.clone()))
                })
                .collect()
        }
        SelectorAtom::Role {
            role,
            name,
            exact,
            checked,
            disabled,
            expanded,
            ..
        } => nodes
            .iter()
            .filter(|n| {
                if !n.role.eq_ignore_ascii_case(role) {
                    return false;
                }
                if let Some(expected_name) = name
                    && !text_matches(&n.name, expected_name, *exact)
                    && !text_matches(&n.text, expected_name, *exact)
                {
                    return false;
                }
                if let Some(c) = checked
                    && n.checked != Some(*c)
                {
                    return false;
                }
                if expanded.is_some() && n.state.expanded != *expanded {
                    return false;
                }
                if let Some(d) = disabled
                    && n.disabled != *d
                {
                    return false;
                }
                true
            })
            .map(|n| raw_node_to_probe(n, frame_url, document_revision, None))
            .collect(),
        SelectorAtom::Text { text, exact } => nodes
            .iter()
            .filter(|n| text_matches(&n.text, text, *exact) || text_matches(&n.name, text, *exact))
            .map(|n| raw_node_to_probe(n, frame_url, document_revision, None))
            .collect(),
        SelectorAtom::Label { text, exact } => {
            let matching_all: Vec<&RawDomNode> = nodes
                .iter()
                .filter(|n| text_matches(&n.name, text, *exact))
                .collect();
            let controls: Vec<&RawDomNode> = matching_all
                .iter()
                .copied()
                .filter(|n| is_labelable_control_node(n))
                .collect();
            let chosen = if controls.is_empty() {
                matching_all
            } else {
                controls
            };
            chosen
                .into_iter()
                .map(|n| raw_node_to_probe(n, frame_url, document_revision, None))
                .collect()
        }
        SelectorAtom::Placeholder { text, exact } => nodes
            .iter()
            .filter(|n| {
                n.placeholder
                    .as_deref()
                    .is_some_and(|p| text_matches(p, text, *exact))
            })
            .map(|n| raw_node_to_probe(n, frame_url, document_revision, None))
            .collect(),
        SelectorAtom::TestId { id } => nodes
            .iter()
            .filter(|n| n.test_id.as_deref() == Some(id.as_str()))
            .map(|n| raw_node_to_probe(n, frame_url, document_revision, None))
            .collect(),
        SelectorAtom::Css { .. } => Vec::new(),
    };

    Ok(matched)
}

#[cfg(test)]
fn match_segment_against_nodes(
    seg: &LocatorSegment,
    nodes: &[RawDomNode],
    frame_url: &str,
    document_revision: u64,
    snapshot: Option<&AriaSnapshot>,
) -> Result<Vec<ElementProbe>, AutomationError> {
    let mut matched =
        match_segment_atom_against_nodes(seg, nodes, frame_url, document_revision, snapshot)?;

    for filter in &seg.filters {
        if let Some(m) = &filter.has_text {
            let mut next = Vec::new();
            for probe in matched {
                if m.matches(&probe.text)? || m.matches(&probe.name)? {
                    next.push(probe);
                }
            }
            matched = next;
        }
        if let Some(m) = &filter.has_not_text {
            let mut next = Vec::new();
            for probe in matched {
                if !m.matches(&probe.text)? && !m.matches(&probe.name)? {
                    next.push(probe);
                }
            }
            matched = next;
        }
    }

    if let Some(nth) = seg.nth {
        matched = nth.select(matched);
    }

    Ok(matched)
}

impl<S: HostCommandSender> PageBackend for LiveCdpPageBackend<S> {
    fn current_tab_id(&self) -> Option<String> {
        Some(self.target.tab_id.clone())
    }

    fn tab_meta(&self, tab_id: &str) -> Result<TabMeta, AutomationError> {
        self.check_tab(tab_id)?;
        let (url, title) =
            match self.cdp_eval_value("JSON.stringify([location.href, document.title || ''])") {
                Ok(Value::String(s)) => serde_json::from_str::<(String, String)>(&s)
                    .unwrap_or_else(|_| (self.target.url.clone(), self.target.title.clone())),
                _ => (self.target.url.clone(), self.target.title.clone()),
            };
        Ok(TabMeta {
            tab_id: self.target.tab_id.clone(),
            url,
            title,
            document_revision: self.target.document_revision,
            is_private: self.target.is_private,
            profile_name: self.target.profile_name.clone(),
            is_disposable_dev_profile: false,
        })
    }

    fn open_tab(&mut self, _url: &str) -> Result<String, AutomationError> {
        Err(AutomationError::Unsupported(
            "opening new tabs inside a single-tab live CDP backend requires `tab.open`".into(),
        ))
    }

    fn goto(&mut self, tab_id: &str, url: &str) -> Result<NavigationResult, AutomationError> {
        self.goto_with_deadline(tab_id, url, NAV_COMMIT_TIMEOUT, NAV_COMMIT_POLL_INTERVAL)
    }

    fn page_html(&self, tab_id: &str) -> Result<String, AutomationError> {
        self.check_tab(tab_id)?;
        let val = self.cdp_eval_value(live_dom_snapshot_js())?;
        let raw = val
            .as_str()
            .ok_or_else(|| AutomationError::Io("live DOM snapshot did not return JSON".into()))?;
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|e| AutomationError::Io(format!("DOM snapshot JSON parse failed: {e}")))?;
        Ok(parsed
            .get("html")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }

    fn read_scoped_text(&mut self, tab_id: &str, args: &Value) -> Result<Value, AutomationError> {
        self.check_tab(tab_id)?;
        let script = format!("({LIVE_READ_TEXT_JS})({args},{CONTROL_STATE_JS})");
        let val = self.cdp_eval_value(&script)?;
        let raw = val.as_str().ok_or_else(|| {
            AutomationError::Io("live read_text probe did not return JSON".into())
        })?;
        let mut parsed: Value = serde_json::from_str(raw)
            .map_err(|e| AutomationError::Io(format!("live read_text JSON parse failed: {e}")))?;

        // If `ref` targets a cross-origin child frame (e.g. `@f1e3`), route directly into that frame.
        if let Some(wanted_ref) = args.get("ref").and_then(Value::as_str)
            && wanted_ref.starts_with("@f")
            && parsed
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|e| !e.is_empty())
        {
            let main_url = parsed
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or(&self.target.url)
                .to_owned();
            let hints: Vec<InaccessibleFrameHint> = parsed
                .get("inaccessible_frames")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            self.ensure_cross_origin_frames(&main_url, &hints);
            let frames = self.child_frames.clone();
            if let Some(cf) = frames
                .iter()
                .find(|f| wanted_ref.starts_with(&format!("@{}e", f.ref_prefix)))
            {
                let child_val = self.cdp_eval_in_frame(Some(cf), &script, false)?;
                if let Some(child_raw) = child_val.as_str()
                    && let Ok(mut child_parsed) = serde_json::from_str::<Value>(child_raw)
                {
                    if let Some(controls) = child_parsed
                        .get_mut("controls")
                        .and_then(Value::as_array_mut)
                    {
                        for c in controls {
                            if let Some(nid) = c.get("node_id").and_then(Value::as_str) {
                                c["node_id"] = json!(qualify_frame_node_id(&cf.frame_id, nid));
                            }
                        }
                    }
                    parsed = child_parsed;
                }
            }
        }

        if let Some(err) = parsed
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Err(AutomationError::InvalidLocator(err.to_owned()));
        }

        // Merge readable cross-origin child frames when present and no single ref was requested.
        if args.get("ref").is_none()
            && let Some(raw_inaccessible) = parsed
                .get("inaccessible_frames")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
                .cloned()
        {
            let hints: Vec<InaccessibleFrameHint> = raw_inaccessible
                .into_iter()
                .filter_map(|v| serde_json::from_value(v).ok())
                .collect();
            let main_url = parsed
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or(&self.target.url)
                .to_owned();
            self.ensure_cross_origin_frames(&main_url, &hints);
            let frames = self.child_frames.clone();
            if !frames.is_empty() {
                let child_args = json!({
                    "scope": args.get("scope").cloned().unwrap_or_else(|| json!("document")),
                    "selector": args.get("selector").cloned().unwrap_or(Value::Null),
                    "ref": Value::Null,
                });
                let child_script =
                    format!("({LIVE_READ_TEXT_JS})({child_args},{CONTROL_STATE_JS})");
                let mut combined_text = parsed
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                for cf in &frames {
                    let Ok(cval) = self.cdp_eval_in_frame(Some(cf), &child_script, false) else {
                        continue;
                    };
                    let Some(craw) = cval.as_str() else {
                        continue;
                    };
                    let Ok(mut cp) = serde_json::from_str::<Value>(craw) else {
                        continue;
                    };
                    if cp
                        .get("error")
                        .and_then(Value::as_str)
                        .is_some_and(|e| !e.is_empty())
                    {
                        continue;
                    }
                    let ctext = cp.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if !ctext.is_empty() {
                        if !combined_text.is_empty() {
                            combined_text.push('\n');
                        }
                        combined_text
                            .push_str(&format!("[frame: {}]\n{ctext}\n[/frame]", cf.title_or_name));
                    }
                    for array_key in ["dialogs", "definition_lists", "tables"] {
                        if let Some(src_arr) = cp.get(array_key).and_then(Value::as_array)
                            && let Some(dst_arr) =
                                parsed.get_mut(array_key).and_then(Value::as_array_mut)
                        {
                            dst_arr.extend(src_arr.iter().cloned());
                        }
                    }
                    if let Some(src_controls) = cp.get_mut("controls").and_then(Value::as_array_mut)
                        && let Some(dst_controls) =
                            parsed.get_mut("controls").and_then(Value::as_array_mut)
                    {
                        for ctrl in src_controls.drain(..) {
                            let mut ctrl = ctrl;
                            if let Some(nid) = ctrl.get("node_id").and_then(Value::as_str) {
                                ctrl["node_id"] = json!(qualify_frame_node_id(&cf.frame_id, nid));
                            }
                            dst_controls.push(ctrl);
                        }
                    }
                    let child_redacted = cp
                        .get("redacted_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if child_redacted > 0 {
                        let prev = parsed
                            .get("redacted_count")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        parsed["redacted_count"] = json!(prev + child_redacted);
                    }
                    if let Some(src_cats) = cp.get("redacted_categories").and_then(Value::as_array)
                        && let Some(dst_cats) = parsed
                            .get_mut("redacted_categories")
                            .and_then(Value::as_array_mut)
                    {
                        for cat in src_cats {
                            if !dst_cats.contains(cat) {
                                dst_cats.push(cat.clone());
                            }
                        }
                    }
                }
                parsed["text"] = json!(combined_text);
            }
        }

        let mut extra_redacted = 0usize;
        redact_json_strings(&mut parsed, &mut extra_redacted);
        if extra_redacted > 0 {
            let prev = parsed
                .get("redacted_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            parsed["redacted_count"] = json!(prev + extra_redacted as u64);
            if let Some(cats) = parsed
                .get_mut("redacted_categories")
                .and_then(Value::as_array_mut)
            {
                let tag = json!("inline_secret");
                if !cats.contains(&tag) {
                    cats.push(tag);
                }
            }
        }
        Ok(parsed)
    }

    fn select_option(
        &mut self,
        tab_id: &str,
        target: &ActionTarget,
        label: &str,
    ) -> Result<Value, AutomationError> {
        self.check_tab(tab_id)?;
        let (frame_ctx, inner_node_id) = {
            let (f, inner) = self.resolve_frame_and_inner(&target.node_id)?;
            (f.cloned(), inner.to_owned())
        };
        let run_once = |this: &Self| -> Result<Value, AutomationError> {
            let opts = json!({
                "nodeId": inner_node_id,
                "label": label,
            });
            let script = format!("({LIVE_SELECT_OPTION_JS})({opts})");
            let val = this.cdp_eval_in_frame(frame_ctx.as_ref(), &script, false)?;
            let raw = val.as_str().ok_or_else(|| {
                AutomationError::Io("live select_option script did not return JSON".into())
            })?;
            serde_json::from_str::<Value>(raw).map_err(|e| {
                AutomationError::Io(format!("live select_option JSON parse failed: {e}"))
            })
        };

        let mut reply = run_once(self)?;
        if reply.get("code").and_then(Value::as_str) == Some("listbox_closed") {
            // Expand custom ARIA combobox once via real input, then re-inspect visible options.
            self.dispatch_click(target)?;
            std::thread::sleep(Duration::from_millis(80));
            reply = run_once(self)?;
        }

        if reply.get("ok").and_then(Value::as_bool) == Some(true)
            && reply.get("kind").and_then(Value::as_str) == Some("aria_listbox_click")
        {
            let raw_opt_id = reply
                .get("option_node_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let opt_id = match &frame_ctx {
                Some(cf) => qualify_frame_node_id(&cf.frame_id, &raw_opt_id),
                None => raw_opt_id,
            };
            let (off_x, off_y) = frame_ctx
                .as_ref()
                .map_or((0.0, 0.0), |cf| (cf.offset_x, cf.offset_y));
            let px = reply
                .pointer("/point/x")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                + off_x;
            let py = reply
                .pointer("/point/y")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                + off_y;
            let click_target = ActionTarget {
                tab_id: target.tab_id.clone(),
                frame_id: target.frame_id.clone(),
                node_id: opt_id.clone(),
                locator_summary: format!("option[{label:?}]"),
                point: (px, py),
                document_revision: target.document_revision,
            };
            self.dispatch_click(&click_target)?;
            std::thread::sleep(Duration::from_millis(40));
            let find = Self::find_element_script(&inner_node_id);
            let readback_js = format!(
                r#"(function(cs) {{
                  {find}
                  if (!el) return JSON.stringify({{ selected_label: null }});
                  const st = cs(el, true);
                  const txt = (el.value || el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim();
                  return JSON.stringify({{
                    selected_label: (st.selected_items && st.selected_items[0]) || txt || null,
                    selected_labels: st.selected_items || (txt ? [txt] : []),
                    expanded: typeof st.expanded === 'boolean' ? st.expanded : null
                  }});
                }})({CONTROL_STATE_JS})"#
            );
            let rb = self
                .cdp_eval_in_frame(frame_ctx.as_ref(), &readback_js, false)
                .ok()
                .and_then(|v| {
                    v.as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                })
                .unwrap_or_else(|| json!({}));
            return Ok(json!({
                "selected": true,
                "kind": "aria_listbox",
                "node_id": target.node_id,
                "option_node_id": opt_id,
                "selected_label": rb.get("selected_label").cloned().unwrap_or_else(|| json!(label)),
                "selected_labels": rb.get("selected_labels").cloned().unwrap_or_else(|| json!([label])),
                "expanded": rb.get("expanded").cloned().unwrap_or(Value::Null),
                "available_options": reply.get("available_options").cloned().unwrap_or_else(|| json!([])),
            }));
        }

        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
            let returned_id = reply
                .get("node_id")
                .and_then(Value::as_str)
                .map(|raw_id| match &frame_ctx {
                    Some(cf) => qualify_frame_node_id(&cf.frame_id, raw_id),
                    None => raw_id.to_owned(),
                })
                .unwrap_or_else(|| target.node_id.clone());
            return Ok(json!({
                "selected": true,
                "kind": reply.get("kind").cloned().unwrap_or_else(|| json!("native_select")),
                "node_id": returned_id,
                "selected_label": reply.get("selected_label").cloned().unwrap_or(Value::Null),
                "selected_value": reply.get("selected_value").cloned().unwrap_or(Value::Null),
                "selected_index": reply.get("selected_index").cloned().unwrap_or(Value::Null),
                "selected_labels": reply.get("selected_labels").cloned().unwrap_or_else(|| json!([])),
                "option_count": reply.get("option_count").cloned().unwrap_or_else(|| json!(0)),
                "available_options": reply.get("available_options").cloned().unwrap_or_else(|| json!([])),
            }));
        }

        let err_msg = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Failed to select option");
        let avail = reply
            .get("available_options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|o| o.get("label").and_then(Value::as_str))
                    .take(12)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let detail = if avail.is_empty() {
            err_msg.to_owned()
        } else {
            format!("{err_msg} (available: {avail})")
        };
        Err(AutomationError::Unsupported(detail))
    }

    fn snapshot(&mut self, tab_id: &str) -> Result<AriaSnapshot, AutomationError> {
        self.snapshot_page(tab_id, 0, 240, None)
            .map(|(page, _)| page)
    }

    fn snapshot_page(
        &mut self,
        tab_id: &str,
        offset: usize,
        limit: usize,
        selector: Option<&str>,
    ) -> Result<(AriaSnapshot, usize), AutomationError> {
        self.check_tab(tab_id)?;
        let payload = self.probe_dom(
            json!({"mode":"snapshot","offset":offset,"limit":limit,"selector":selector}),
        )?;
        let total = payload.total.max(payload.nodes.len());
        let url = if payload.url.is_empty() {
            self.target.url.clone()
        } else {
            payload.url
        };
        let title = if payload.title.is_empty() {
            self.target.title.clone()
        } else {
            payload.title
        };
        let nodes: Vec<SnapshotNode> = payload
            .nodes
            .into_iter()
            .filter(|n| n.visibility.check_visible(n.bbox).is_ok())
            .map(|n| SnapshotNode {
                ref_id: n.ref_id.unwrap_or_default(),
                node_id: n.node_id,
                frame_id: n.frame_id.unwrap_or_else(|| "main".to_owned()),
                role: n.role,
                name: normalize_ws(&n.name),
                value: n.value,
                disabled: n.disabled,
                checked: n.checked,
                state: n.state,
                in_shadow_dom: n.in_shadow_dom,
                depth: n.depth,
            })
            .collect();
        let snap = AriaSnapshot::new(
            self.target.tab_id.clone(),
            url,
            title,
            self.target.document_revision,
            nodes,
        );
        self.last_snapshot = Some(snap.clone());
        Ok((snap, total))
    }

    fn resolve_locator(
        &mut self,
        tab_id: &str,
        locator: &Locator,
    ) -> Result<Vec<ElementProbe>, AutomationError> {
        self.check_tab(tab_id)?;
        if locator.segments.is_empty() {
            return Err(AutomationError::InvalidLocator("empty locator".into()));
        }
        let mut dom_cache = if locator_needs_dom_probe(&locator.segments) {
            let query = match locator.segments.as_slice() {
                [seg] if seg.filters.is_empty() => match &seg.atom {
                    SelectorAtom::Role { role, .. } => json!({"role":role.to_ascii_lowercase()}),
                    SelectorAtom::SnapshotRef { ref_id, .. } => {
                        json!({"ref":normalize_snapshot_ref(ref_id)?})
                    }
                    _ => json!({}),
                },
                _ => json!({}),
            };
            Some(self.probe_dom(query)?)
        } else {
            None
        };
        self.resolve_segments_scoped(tab_id, &locator.segments, None, &mut dom_cache)
    }

    fn reveal_for_input(&mut self, tab_id: &str, node_id: &str) -> Result<bool, AutomationError> {
        self.check_tab(tab_id)?;
        let (frame_ctx, inner_id) = {
            let (f, inner) = self.resolve_frame_and_inner(node_id)?;
            (f.cloned(), inner.to_owned())
        };
        let find = Self::find_element_script(&inner_id);
        let js = format!(
            r#"(() => {{
            {find}
            if (!el?.isConnected) return false;
            let moved = false;
            const win = el.ownerDocument?.defaultView || window;
            const r = el.getBoundingClientRect();
            const x = r.x + r.width / 2, y = r.y + r.height / 2;
            let clipped = x < 0 || y < 0 || x >= win.innerWidth || y >= win.innerHeight;
            for (let p = el; !clipped && (p = p.parentElement || p.getRootNode()?.host);) {{
                const pWin = p.ownerDocument?.defaultView || win;
                const style = pWin.getComputedStyle(p), rect = p.getBoundingClientRect();
                clipped = (style.overflowY !== 'visible' && (y < rect.top || y >= rect.bottom))
                       || (style.overflowX !== 'visible' && (x < rect.left || x >= rect.right));
            }}
            if (clipped) {{
                el.scrollIntoView({{block:'center', inline:'center', behavior:'instant'}});
                const after = el.getBoundingClientRect();
                moved = Math.abs(r.x-after.x) > .01 || Math.abs(r.y-after.y) > .01;
            }}
            try {{
                let curWin = win;
                let guard = 0;
                while (curWin && curWin !== window && curWin.frameElement && guard++ < 8) {{
                    const fe = curWin.frameElement;
                    const pWin = fe.ownerDocument?.defaultView || window;
                    const fr = fe.getBoundingClientRect();
                    if (fr.bottom <= 0 || fr.top >= pWin.innerHeight || fr.right <= 0 || fr.left >= pWin.innerWidth) {{
                        fe.scrollIntoView({{block:'center', inline:'center', behavior:'instant'}});
                        moved = true;
                    }}
                    curWin = pWin;
                }}
            }} catch (_) {{}}
            return moved;
        }})()"#
        );
        Ok(self
            .cdp_eval_in_frame(frame_ctx.as_ref(), &js, false)?
            .as_bool()
            .unwrap_or(false))
    }

    fn advance_frame(&mut self, _tab_id: &str) {
        std::thread::sleep(Duration::from_millis(16));
    }

    fn hit_test(&self, tab_id: &str, frame_id: &str, x: f64, y: f64) -> Option<String> {
        self.check_tab(tab_id).ok()?;
        let child_ctx = if frame_id != "main" {
            self.child_frames.iter().find(|f| f.frame_id == frame_id)
        } else {
            None
        };
        let (hx, hy) = match child_ctx {
            Some(cf) => (x - cf.offset_x, y - cf.offset_y),
            None => (x, y),
        };
        let js = format!(
            r#"(function(x, y) {{
              let doc = document;
              let cx = x, cy = y;
              let el = doc.elementFromPoint(cx, cy);
              let guard = 0;
              while (el && guard++ < 16) {{
                if (el.shadowRoot && typeof el.shadowRoot.elementFromPoint === 'function') {{
                  const deeper = el.shadowRoot.elementFromPoint(cx, cy);
                  if (deeper && deeper !== el) {{ el = deeper; continue; }}
                }}
                const tag = el.tagName ? el.tagName.toLowerCase() : '';
                if (tag === 'iframe' || tag === 'frame') {{
                  try {{
                    const childDoc = el.contentDocument || (el.contentWindow && el.contentWindow.document) || null;
                    if (childDoc && typeof childDoc.elementFromPoint === 'function') {{
                      const pWin = (el.ownerDocument && el.ownerDocument.defaultView) || window;
                      const fr = el.getBoundingClientRect();
                      const cs = pWin.getComputedStyle(el);
                      cx -= fr.left + (parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0);
                      cy -= fr.top + (parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0);
                      const inner = childDoc.elementFromPoint(cx, cy);
                      if (inner) {{ doc = childDoc; el = inner; continue; }}
                    }}
                  }} catch (_) {{}}
                }}
                break;
              }}
              let cur = el;
              let walkGuard = 0;
              while (cur && walkGuard++ < 64) {{
                const id = document[Symbol.for('omasium.liveDom.v1')]?.ids.get(cur);
                if (id) return id;
                cur = cur.parentElement
                  || (cur.getRootNode && cur.getRootNode().host)
                  || (cur.ownerDocument && cur.ownerDocument.defaultView && cur.ownerDocument.defaultView !== window && cur.ownerDocument.defaultView.frameElement)
                  || null;
              }}
              return null;
            }})({hx}, {hy})"#
        );
        let raw_id = self
            .cdp_eval_in_frame(child_ctx, &js, false)
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))?;
        Some(match child_ctx {
            Some(cf) => qualify_frame_node_id(&cf.frame_id, &raw_id),
            None => raw_id,
        })
    }

    fn is_descendant_or_self(
        &self,
        tab_id: &str,
        _frame_id: &str,
        ancestor_id: &str,
        candidate_id: &str,
    ) -> bool {
        if ancestor_id == candidate_id {
            return true;
        }
        if self.check_tab(tab_id).is_err() {
            return false;
        }
        let Ok((anc_frame, anc_inner)) = self.resolve_frame_and_inner(ancestor_id) else {
            return false;
        };
        let Ok((cand_frame, cand_inner)) = self.resolve_frame_and_inner(candidate_id) else {
            return false;
        };
        if anc_frame.map(|f| f.frame_id.as_str()) != cand_frame.map(|f| f.frame_id.as_str()) {
            return false;
        }
        let a = serde_json::to_string(anc_inner).unwrap_or_else(|_| "\"\"".into());
        let c = serde_json::to_string(cand_inner).unwrap_or_else(|_| "\"\"".into());
        let js = format!(
            r#"(function(a, c) {{
              const nodes = document[Symbol.for('omasium.liveDom.v1')]?.byId;
              const anc = nodes?.get(a)?.deref();
              const cand = nodes?.get(c)?.deref();
              if (!anc || !cand) return false;
              if (anc === cand || (anc.ownerDocument === cand.ownerDocument && anc.contains(cand))) return true;
              let cur = cand;
              let guard = 0;
              while (cur && guard++ < 128) {{
                if (cur === anc) return true;
                cur = cur.parentNode
                  || cur.host
                  || (cur.nodeType === 9 && cur.defaultView && cur.defaultView !== window && cur.defaultView.frameElement)
                  || null;
              }}
              return false;
            }})({a}, {c})"#
        );
        self.cdp_eval_in_frame(anc_frame, &js, false)
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    fn dispatch_click(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        self.last_click_used_fallback = false;
        let (frame_ctx, inner_id) = {
            let (f, inner) = self.resolve_frame_and_inner(&target.node_id)?;
            (f.cloned(), inner.to_owned())
        };

        // Background tabs and windows parked on an inactive workspace/Space report
        // `document.hidden === true` and stall Chromium Viz pointer ACKs. Go straight
        // to the trusted `userGesture: true` DOM activation path (~5 ms, zero timeout).
        if self.is_document_hidden(frame_ctx.as_ref()) {
            self.dispatch_dom_activation_fallback(frame_ctx.as_ref(), &inner_id, target.point)?;
            self.last_click_used_fallback = true;
            return Ok(());
        }

        let (cx, cy) = target.point;
        for (ev_type, click_count, timeout, allow_fallback) in [
            ("mouseMoved", 0, POINTER_MOVE_TIMEOUT, true),
            ("mousePressed", 1, POINTER_PRESS_TIMEOUT, true),
            ("mouseReleased", 1, POINTER_RELEASE_TIMEOUT, false),
        ] {
            let res = self.bridge.call(
                &self.sender,
                self.target.view_id,
                "Input.dispatchMouseEvent",
                json!({
                    "type": ev_type,
                    "x": cx,
                    "y": cy,
                    "button": "left",
                    "clickCount": click_count,
                }),
                None,
                timeout,
            );
            match res {
                Ok(_) => {}
                Err(err) if allow_fallback && is_cdp_timeout_error(&err) => {
                    // Never invoke DOM click after `mousePressed` already succeeded (zero double-click).
                    self.dispatch_dom_activation_fallback(
                        frame_ctx.as_ref(),
                        &inner_id,
                        target.point,
                    )?;
                    self.last_click_used_fallback = true;
                    return Ok(());
                }
                Err(err) => return Err(AutomationError::Io(err)),
            }
        }
        Ok(())
    }

    fn last_click_activation_mode(&self) -> &'static str {
        if self.last_click_used_fallback {
            "dom_fallback"
        } else {
            "pointer"
        }
    }

    fn dispatch_fill(&mut self, target: &ActionTarget, value: &str) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let (frame_ctx, inner_id) = {
            let (f, inner) = self.resolve_frame_and_inner(&target.node_id)?;
            (f.cloned(), inner.to_owned())
        };
        let editor = Self::editor_script(&inner_id);
        // Select only the text inside the target. Global Ctrl+A, Backspace
        // or Escape can delete every chip from a multi-select.
        let js = format!(
            r#"(() => {{
            {editor}
            if (!field.matches('input,textarea') || field.matches('[readonly],[aria-readonly="true"]') ||
                (field.localName === 'input' && !['text','search','tel','url','email','password','number'].includes(field.type))) return false;
            const state = {CONTROL_STATE_JS}(field,true);
            const before = {{ empty: !field.value, selected: state.multiselectable ? state.selected_items : null,
                count:state.selected_count }};
            if (before.empty) return before;
            field.select();
            if (!field.isConnected || (field.getRootNode().activeElement !== field && field.ownerDocument?.activeElement !== field)) return false;
            if (field.selectionStart !== null && (field.selectionStart !== 0 || field.selectionEnd !== field.value.length)) return false;
            return before;
        }})()"#
        );
        let before = self.cdp_eval_in_frame(frame_ctx.as_ref(), &js, false)?;
        match before.get("empty").and_then(Value::as_bool) {
            Some(true) if value.is_empty() => return Ok(()),
            Some(_) => {}
            None => {
                return Err(AutomationError::Unsupported(
                    "The target must be one focused, writable text field".into(),
                ));
            }
        }
        self.bridge
            .call(
                &self.sender,
                self.target.view_id,
                "Input.insertText",
                json!({"text":value}),
                None,
                Duration::from_secs(3),
            )
            .map_err(AutomationError::Io)?;
        // A cancelled beforeinput also returns a successful CDP reply.
        // Confirm the result without retrying, re-focusing or returning
        // the contents of the field to the client.
        let find = Self::find_element_script(&inner_id);
        let expected = json!(value);
        let verify = format!(
            r#"(() => {{
            {find}
            if (!el?.isConnected) return false;
            const field = el.matches('input,textarea') ? el :
                [...el.querySelectorAll('input:not([type="hidden"]),textarea')].find(n => n.checkVisibility());
            if (!field) return false;
            const state = {CONTROL_STATE_JS}(field,true);
            return {{ matches:field.value === {expected}, selected:state.selected_items, count:state.selected_count }};
        }})()"#
        );
        let after = self.cdp_eval_in_frame(frame_ctx.as_ref(), &verify, false)?;
        if after.is_object()
            && !before["selected"].is_null()
            && (before["selected"] != after["selected"] || before["count"] != after["count"])
        {
            return Err(AutomationError::SelectionChanged);
        }
        if after.get("matches").and_then(Value::as_bool) != Some(true) {
            return Err(AutomationError::InputNotConfirmed);
        }
        Ok(())
    }

    fn dispatch_type(&mut self, target: &ActionTarget, text: &str) -> Result<(), AutomationError> {
        self.dispatch_focus(target)?;
        for ch in text.chars() {
            let s = ch.to_string();
            let _ = self
                .bridge
                .call(
                    &self.sender,
                    self.target.view_id,
                    "Input.dispatchKeyEvent",
                    json!({ "type": "char", "text": s }),
                    None,
                    Duration::from_secs(3),
                )
                .map_err(AutomationError::Io)?;
        }
        Ok(())
    }

    fn dispatch_press(&mut self, target: &ActionTarget, key: &str) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let (frame_ctx, inner_id) = {
            let (f, inner) = self.resolve_frame_and_inner(&target.node_id)?;
            (f.cloned(), inner.to_owned())
        };
        let key = match key {
            "Esc" => "Escape",
            "Space" => " ",
            other => other,
        };
        let (code, vk) = map_dom_key_to_cdp(key);
        if matches!(key, "Escape" | "Backspace" | "Delete") {
            let editor = Self::editor_script(&inner_id);
            let escape = key == "Escape";
            let js = format!(
                r#"(() => {{
                {editor}
                const state = {CONTROL_STATE_JS}(field,true);
                return state.multiselectable && ({escape} || !field.value) ? 'risk' : 'ready';
            }})()"#
            );
            match self
                .cdp_eval_in_frame(frame_ctx.as_ref(), &js, false)?
                .as_str()
            {
                Some("risk") => return Err(AutomationError::SelectionAtRisk(key.into())),
                Some("ready") => {}
                _ => {
                    return Err(AutomationError::NotFound {
                        locator: target.node_id.clone(),
                    });
                }
            }
        } else {
            self.dispatch_focus(target)?;
        }
        for ev_type in ["rawKeyDown", "keyUp"] {
            let _ = self
                .bridge
                .call(
                    &self.sender,
                    self.target.view_id,
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": ev_type,
                        "key": key,
                        "code": code,
                        "windowsVirtualKeyCode": vk,
                        "nativeVirtualKeyCode": vk,
                    }),
                    None,
                    Duration::from_secs(3),
                )
                .map_err(AutomationError::Io)?;
        }
        Ok(())
    }

    fn dispatch_set_checked(
        &mut self,
        target: &ActionTarget,
        checked: bool,
    ) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let (frame_ctx, inner_id) = {
            let (f, inner) = self.resolve_frame_and_inner(&target.node_id)?;
            (f.cloned(), inner.to_owned())
        };
        let find = Self::find_element_script(&inner_id);
        let js = format!(
            r#"(function(desired) {{
              {find}
              if (!el) return false;
              if (Boolean(el.checked) !== desired) el.click();
              return true;
            }})({checked})"#
        );
        let ok = self
            .cdp_eval_in_frame(frame_ctx.as_ref(), &js, true)?
            .as_bool()
            .unwrap_or(false);
        if !ok {
            return Err(AutomationError::NotFound {
                locator: target.node_id.clone(),
            });
        }
        Ok(())
    }

    fn dispatch_hover(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let (frame_ctx, inner_id) = {
            let (f, inner) = self.resolve_frame_and_inner(&target.node_id)?;
            (f.cloned(), inner.to_owned())
        };
        if self.is_document_hidden(frame_ctx.as_ref()) {
            return self.dispatch_dom_hover_fallback(frame_ctx.as_ref(), &inner_id, target.point);
        }
        let (cx, cy) = target.point;
        match self.bridge.call(
            &self.sender,
            self.target.view_id,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": cx, "y": cy }),
            None,
            POINTER_MOVE_TIMEOUT,
        ) {
            Ok(_) => Ok(()),
            Err(err) if is_cdp_timeout_error(&err) => {
                self.dispatch_dom_hover_fallback(frame_ctx.as_ref(), &inner_id, target.point)
            }
            Err(err) => Err(AutomationError::Io(err)),
        }
    }

    fn dispatch_focus(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let (frame_ctx, inner_id) = {
            let (f, inner) = self.resolve_frame_and_inner(&target.node_id)?;
            (f.cloned(), inner.to_owned())
        };
        let editor = Self::editor_script(&inner_id);
        let js = format!("(() => {{ {editor} return true; }})()");
        if self
            .cdp_eval_in_frame(frame_ctx.as_ref(), &js, false)?
            .as_bool()
            != Some(true)
        {
            return Err(AutomationError::NotFound {
                locator: target.node_id.clone(),
            });
        }
        Ok(())
    }

    fn read_text_content(&self, target: &ActionTarget) -> Result<Option<String>, AutomationError> {
        self.check_tab(&target.tab_id)?;
        let (frame_ctx, inner_id) = self.resolve_frame_and_inner(&target.node_id)?;
        let find = Self::find_element_script(inner_id);
        let js = format!(
            r#"(function() {{
              {find}
              if (!el) return null;
              return (el.innerText || el.textContent || '').trim();
            }})()"#
        );
        Ok(self
            .cdp_eval_in_frame(frame_ctx, &js, false)?
            .as_str()
            .map(ToOwned::to_owned))
    }

    fn capture_screenshot(
        &mut self,
        tab_id: &str,
        opts: &ScreenshotOptions,
    ) -> Result<ScreenshotArtifact, AutomationError> {
        self.check_tab(tab_id)?;
        let fmt = if opts.format.eq_ignore_ascii_case("jpeg") {
            "jpeg"
        } else {
            "png"
        };
        let mut params = json!({"format":fmt,"fromSurface":true});
        let mut time_origin = None;
        if opts.full_page || opts.selector.is_some() {
            if opts.full_page && opts.selector.is_some() {
                return Err(AutomationError::InvalidLocator(
                    "Choose one element or the full page".into(),
                ));
            }
            let selector = json!(opts.selector);
            let metrics=self.cdp_eval_value(&format!(r#"(() => {{
              const selector = {selector};
              const elem = selector === null ? document.documentElement : document.querySelector(selector);
              if (!elem) return null;
              const r=elem.getBoundingClientRect();
              const width=selector===null ? elem.scrollWidth : r.width;
              const height=selector===null ? elem.scrollHeight : r.height;
              return {{time:performance.timeOrigin, scale:devicePixelRatio,
                x:selector===null ? 0 : r.left+scrollX, y:selector===null ? 0 : r.top+scrollY,
                width, height}};
            }})()"#))?;
            let dim = |key: &str| metrics.get(key).and_then(Value::as_f64).unwrap_or_default();
            let (w, h, dpr) = (dim("width"), dim("height"), dim("scale"));
            if w <= 0.0
                || h <= 0.0
                || dpr <= 0.0
                || w.max(h) * dpr > 16384.0
                || w * h * dpr * dpr > 32_000_000.0
                || dim("x") < 0.
                || dim("y") < 0.
            {
                return Err(AutomationError::Unsupported(
                    "Missing, clipped or oversized capture target".into(),
                ));
            }
            time_origin = metrics.get("time").cloned();
            params["captureBeyondViewport"] = json!(true);
            params["clip"] = json!({"x":dim("x"),"y":dim("y"),"width":w,"height":h,"scale":1});
        }
        let reply = self
            .bridge
            .call(
                &self.sender,
                self.target.view_id,
                "Page.captureScreenshot",
                params,
                None,
                Duration::from_secs(5),
            )
            .map_err(AutomationError::Io)?;
        let data_b64 = reply
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if data_b64.len() > 48 * 1024 * 1024 || data_b64.is_empty() {
            return Err(AutomationError::Io(
                "Empty or oversized screenshot reply".into(),
            ));
        }
        if let Some(time) = time_origin
            && self.cdp_eval_value("performance.timeOrigin")? != time
        {
            return Err(AutomationError::Io(
                "Document changed during capture".into(),
            ));
        }
        let bytes = base64_decode_simple(data_b64);
        let bytes_len = bytes.len();
        let (width, height) = parse_image_dimensions(&bytes);
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 32_000_000 {
            return Err(AutomationError::Io("Invalid screenshot dimensions".into()));
        }
        let sha = sha256_hex(&bytes);
        if let Some(path) = &opts.path {
            use std::io::Write;
            let file = std::path::Path::new(path);
            let folder = file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            let mut temp = tempfile::NamedTempFile::new_in(folder)
                .map_err(|e| AutomationError::Io(e.to_string()))?;
            temp.write_all(&bytes)
                .map_err(|e| AutomationError::Io(e.to_string()))?;
            temp.persist_noclobber(file)
                .map_err(|e| AutomationError::Io(e.to_string()))?;
        }
        Ok(ScreenshotArtifact {
            mime_type: format!("image/{fmt}"),
            width,
            height,
            bytes,
            bytes_len,
            sha256: sha,
            path: opts.path.clone(),
        })
    }

    fn eval_js(&mut self, tab_id: &str, script: &str) -> Result<Value, AutomationError> {
        self.check_tab(tab_id)?;
        self.cdp_eval_value(script)
    }

    fn subscribe_events(&mut self, tab_id: &str) -> Result<EventSubscriptionId, AutomationError> {
        self.check_tab(tab_id)?;
        if self.target.is_private {
            return Err(AutomationError::PrivateWindowForbidden);
        }
        let mut map = self.bridge.events.lock().unwrap();
        if map.len() >= 128 {
            return Err(AutomationError::Io(
                "Page subscription limit reached".into(),
            ));
        }
        let id = self.bridge.next_request_id.fetch_add(1, Ordering::Relaxed);
        map.insert(
            id,
            Subscription {
                view_id: self.target.view_id,
                tab_id: self.target.tab_id.clone(),
                events: vec![],
                closed: None,
            },
        );
        self.subscriptions.insert(id);
        Ok(EventSubscriptionId(id))
    }

    fn unsubscribe_events(&mut self, tab_id: &str, id: EventSubscriptionId) {
        if self.check_tab(tab_id).is_ok() && self.subscriptions.remove(&id.0) {
            self.bridge.events.lock().unwrap().remove(&id.0);
        }
    }

    fn poll_events(&mut self, tab_id: &str, id: EventSubscriptionId) -> Vec<PageEvent> {
        self.poll_events_checked(tab_id, id).unwrap_or_default()
    }

    fn poll_events_checked(
        &mut self,
        tab_id: &str,
        id: EventSubscriptionId,
    ) -> Result<Vec<PageEvent>, AutomationError> {
        self.check_tab(tab_id)?;
        let mut map = self.bridge.events.lock().unwrap();
        let sub = map
            .get_mut(&id.0)
            .filter(|_| self.subscriptions.contains(&id.0))
            .ok_or_else(|| AutomationError::Io("Page subscription is no longer active".into()))?;
        if sub.events.is_empty()
            && let Some(reason) = sub.closed
        {
            return Err(AutomationError::Io(reason.into()));
        }
        Ok(std::mem::take(&mut sub.events))
    }

    fn add_route(
        &mut self,
        tab_id: &str,
        _pattern: UrlPattern,
        _handler: RouteHandler,
    ) -> Result<RouteId, AutomationError> {
        self.check_tab(tab_id)?;
        Err(AutomationError::Unsupported(
            "network route interception requires Fetch/network event streaming in omasium-cef"
                .into(),
        ))
    }

    fn remove_route(&mut self, _tab_id: &str, _route_id: RouteId) -> bool {
        false
    }

    fn dispatch_network_request(
        &mut self,
        tab_id: &str,
        _request: NetworkRequest,
    ) -> Result<Option<NetworkResponse>, AutomationError> {
        self.check_tab(tab_id)?;
        Err(AutomationError::Unsupported(
            "synthetic network request dispatch requires Fetch/network event streaming in omasium-cef"
                .into(),
        ))
    }

    fn pop_pending_route(&mut self, _tab_id: &str) -> Option<PendingRouteRequest> {
        None
    }

    fn complete_pending_route(
        &mut self,
        tab_id: &str,
        _pending_id: u64,
        _action: RouteAction,
    ) -> Result<NetworkResponse, AutomationError> {
        self.check_tab(tab_id)?;
        Err(AutomationError::Unsupported(
            "pending network route completion requires Fetch/network event streaming in omasium-cef"
                .into(),
        ))
    }
}

/// Build a composable Playwright [`Locator`] from JSON action arguments
/// (`ref`, `locator`, `selector`, `role`+`name`, `text`, `label`, `placeholder`).
pub fn parse_locator_from_args(args: &Value) -> Result<Locator, AutomationError> {
    if let Some(raw_ref) = args
        .get("ref")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Locator::from_ref(raw_ref, None);
    }
    if let Some(expr) = args
        .get("locator")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Locator::parse(expr);
    }
    if let Some(sel) = args
        .get("selector")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(Locator::from_css(sel));
    }
    if let Some(role) = args
        .get("role")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let opts = RoleOptions {
            name: args
                .get("name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            exact: args.get("exact").and_then(Value::as_bool).unwrap_or(false),
            expanded: args.get("expanded").and_then(Value::as_bool),
            ..RoleOptions::default()
        };
        return Ok(Locator::from_role(role, opts));
    }
    if let Some(label) = args
        .get("label")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(Locator::from_label(
            label,
            args.get("exact").and_then(Value::as_bool).unwrap_or(false),
        ));
    }
    if let Some(ph) = args
        .get("placeholder")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(Locator::from_placeholder(
            ph,
            args.get("exact").and_then(Value::as_bool).unwrap_or(false),
        ));
    }
    if let Some(text) = args
        .get("text")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Ok(Locator::from_text(
            text,
            args.get("exact").and_then(Value::as_bool).unwrap_or(false),
        ));
    }
    Err(AutomationError::InvalidLocator(
        "provide one of 'ref', 'locator', 'selector', 'role', 'label', 'placeholder', or 'text'"
            .into(),
    ))
}

/// Verified visible `<canvas>` element region strictly clamped to the live viewport.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CanvasRegionProbe {
    pub canvas_node_id: String,
    pub clip_x: i32,
    pub clip_y: i32,
    pub clip_width: u32,
    pub clip_height: u32,
    pub time_origin_bits: u64,
}

/// Verified connected `<input type="file">` target metadata for single-file user-picker grants.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileInputProbe {
    pub element_node_id: String,
    pub input_label: String,
    pub accept_hint: String,
}

/// Verified regular file metadata chosen by the browser owner through the native OS picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedLocalFile {
    pub canonical_path: PathBuf,
    pub file_name: String,
    pub size_bytes: u64,
}

/// Maximum logical dimensions and encoded payload size for consented in-memory `<canvas>` views.
pub const CANVAS_VIEW_MAX_WIDTH: u32 = 1280;
pub const CANVAS_VIEW_MAX_HEIGHT: u32 = 800;
pub const CANVAS_VIEW_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Validate a human-selected local file path: canonicalize symlinks, require a regular
/// readable file (rejecting directories, FIFOs, sockets, and device nodes), and extract
/// its basename and exact byte size.
pub fn validate_regular_file_choice(path: &std::path::Path) -> Result<ValidatedLocalFile, String> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|e| format!("Selected file could not be resolved: {e}"))?;
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("Selected file metadata unavailable: {e}"))?;
    if !meta.is_file() {
        return Err(
            "Choose a single regular file (directories and special files are not allowed)".into(),
        );
    }
    let file_name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| "Selected file has an invalid filename".to_owned())?
        .to_owned();
    Ok(ValidatedLocalFile {
        canonical_path: canonical,
        file_name,
        size_bytes: meta.len(),
    })
}

/// Probe a visible `<canvas>` element (via optional `@eN` ref or CSS selector piercing open
/// shadow roots) and compute its viewport-clamped region (`<= 1280×800`).
pub fn probe_canvas_region<S: HostCommandSender + ?Sized>(
    bridge: &LiveCdpBridge,
    sender: &S,
    view_id: u64,
    ref_id: Option<&str>,
    selector: Option<&str>,
    max_width: u32,
    max_height: u32,
) -> Result<CanvasRegionProbe, AutomationError> {
    let mw = max_width.clamp(64, CANVAS_VIEW_MAX_WIDTH);
    let mh = max_height.clamp(64, CANVAS_VIEW_MAX_HEIGHT);
    let sel = selector.unwrap_or("canvas");
    let opts = json!({
        "ref": ref_id,
        "selector": sel,
        "maxWidth": mw,
        "maxHeight": mh,
    });
    let js = format!(
        r#"(function(o) {{
          const key = Symbol.for('omasium.liveDom.v1');
          const state = document[key] ||= {{
            ids: new WeakMap(), refs: new WeakMap(), next: 0, nextRef: 0,
            byId: new Map(), cleanup: new FinalizationRegistry(id => state.byId.delete(id))
          }};
          function idOf(el) {{
            if (!state.ids.has(el)) {{
              const id = 'n' + performance.timeOrigin + '_' + (++state.next);
              state.ids.set(el, id);
              state.byId.set(id, new WeakRef(el));
              state.cleanup.register(el, id);
            }}
            return state.ids.get(el);
          }}
          function queryDeep(root, selector, out) {{
            for (const el of root.querySelectorAll(selector)) out.push(el);
            for (const el of root.querySelectorAll('*')) {{
              if (el.shadowRoot) queryDeep(el.shadowRoot, selector, out);
            }}
          }}
          let el = null;
          if (o.ref) {{
            for (const weak of state.byId.values()) {{
              const cand = weak.deref();
              if (cand && cand.isConnected && state.refs.get(cand) === o.ref) {{ el = cand; break; }}
            }}
          }} else {{
            const matches = [];
            try {{ queryDeep(document, o.selector, matches); }} catch (e) {{
              return JSON.stringify({{ ok: false, error: 'Invalid CSS selector' }});
            }}
            const visible = matches.filter(c => {{
              if (!c.isConnected || c.tagName.toLowerCase() !== 'canvas') return false;
              const cs = getComputedStyle(c);
              if (cs.display === 'none' || cs.visibility === 'hidden' || Number(cs.opacity) <= 0) return false;
              const r = c.getBoundingClientRect();
              return r.width > 0 && r.height > 0;
            }});
            if (visible.length === 1) el = visible[0];
            else if (visible.length > 1) return JSON.stringify({{ ok: false, error: 'Multiple visible <canvas> elements matched; specify selector or ref' }});
          }}
          if (!el || !el.isConnected) return JSON.stringify({{ ok: false, error: 'Target <canvas> element not found' }});
          if (el.tagName.toLowerCase() !== 'canvas') return JSON.stringify({{ ok: false, error: 'Target element is not a <canvas>' }});
          const cs = getComputedStyle(el);
          if (cs.display === 'none' || cs.visibility === 'hidden' || Number(cs.opacity) <= 0) {{
            return JSON.stringify({{ ok: false, error: 'Target <canvas> is not visible' }});
          }}
          const r = el.getBoundingClientRect();
          const x1 = Math.max(0, Math.floor(r.left));
          const y1 = Math.max(0, Math.floor(r.top));
          const x2 = Math.min(Math.floor(window.innerWidth || 0), Math.ceil(r.right));
          const y2 = Math.min(Math.floor(window.innerHeight || 0), Math.ceil(r.bottom));
          const w = Math.min(o.maxWidth, x2 - x1);
          const h = Math.min(o.maxHeight, y2 - y1);
          if (w <= 0 || h <= 0) {{
            return JSON.stringify({{ ok: false, error: 'Target <canvas> is outside the visible viewport' }});
          }}
          return JSON.stringify({{
            ok: true,
            canvas_node_id: idOf(el),
            clip_x: x1,
            clip_y: y1,
            clip_width: w,
            clip_height: h,
            time_origin: performance.timeOrigin
          }});
        }})({opts})"#
    );
    let reply = bridge
        .call(
            sender,
            view_id,
            "Runtime.evaluate",
            json!({ "expression": js, "returnByValue": true, "awaitPromise": false }),
            None,
            Duration::from_secs(3),
        )
        .map_err(AutomationError::Io)?;
    let raw = reply
        .pointer("/result/value")
        .and_then(Value::as_str)
        .ok_or_else(|| AutomationError::Io("Canvas probe did not return JSON".into()))?;
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|e| AutomationError::Io(format!("Canvas probe JSON parse failed: {e}")))?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Canvas element unavailable");
        return Err(AutomationError::InvalidLocator(msg.to_owned()));
    }
    let clip_x = parsed["clip_x"].as_i64().unwrap_or(0) as i32;
    let clip_y = parsed["clip_y"].as_i64().unwrap_or(0) as i32;
    let clip_width = (parsed["clip_width"].as_u64().unwrap_or(0) as u32).min(mw);
    let clip_height = (parsed["clip_height"].as_u64().unwrap_or(0) as u32).min(mh);
    let time_origin_bits = parsed["time_origin"].as_f64().unwrap_or(0.0).to_bits();
    let canvas_node_id = parsed["canvas_node_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if canvas_node_id.is_empty() || clip_width == 0 || clip_height == 0 {
        return Err(AutomationError::Unsupported(
            "Invalid or empty <canvas> viewport region".into(),
        ));
    }
    Ok(CanvasRegionProbe {
        canvas_node_id,
        clip_x,
        clip_y,
        clip_width,
        clip_height,
        time_origin_bits,
    })
}

/// Capture a single ephemeral, region-limited `<canvas>` frame strictly in memory
/// (`captureBeyondViewport: false`, zero disk output, zero recording).
pub fn capture_canvas_in_memory<S: HostCommandSender + ?Sized>(
    bridge: &LiveCdpBridge,
    sender: &S,
    view_id: u64,
    probe: &CanvasRegionProbe,
    format: &str,
) -> Result<Value, AutomationError> {
    let fmt = if format.eq_ignore_ascii_case("jpeg") {
        "jpeg"
    } else {
        "png"
    };
    let w = probe.clip_width.min(CANVAS_VIEW_MAX_WIDTH);
    let h = probe.clip_height.min(CANVAS_VIEW_MAX_HEIGHT);
    if w == 0 || h == 0 || probe.clip_x < 0 || probe.clip_y < 0 {
        return Err(AutomationError::Unsupported(
            "Invalid region-limited <canvas> bounds".into(),
        ));
    }
    // Re-verify the exact canvas node is still connected and document timeOrigin matches.
    let find = LiveCdpPageBackend::<HostSender>::find_element_script(&probe.canvas_node_id);
    let verify_js = format!(
        r#"(() => {{
          {find}
          if (!el || !el.isConnected || el.tagName.toLowerCase() !== 'canvas') return null;
          return performance.timeOrigin;
        }})()"#
    );
    let before = bridge
        .call(
            sender,
            view_id,
            "Runtime.evaluate",
            json!({ "expression": verify_js, "returnByValue": true, "awaitPromise": false }),
            None,
            Duration::from_secs(2),
        )
        .map_err(AutomationError::Io)?;
    let before_origin = before
        .pointer("/result/value")
        .and_then(Value::as_f64)
        .ok_or_else(|| AutomationError::Io("Target <canvas> changed before capture".into()))?;
    if before_origin.to_bits() != probe.time_origin_bits {
        return Err(AutomationError::Io(
            "Document navigated before consented canvas view".into(),
        ));
    }

    let reply = bridge
        .call(
            sender,
            view_id,
            "Page.captureScreenshot",
            json!({
                "format": fmt,
                "fromSurface": true,
                "captureBeyondViewport": false,
                "clip": {
                    "x": probe.clip_x,
                    "y": probe.clip_y,
                    "width": w,
                    "height": h,
                    "scale": 1
                }
            }),
            None,
            Duration::from_secs(5),
        )
        .map_err(AutomationError::Io)?;
    let data_b64 = reply
        .get("data")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if data_b64.is_empty() {
        return Err(AutomationError::Io("Empty canvas view reply".into()));
    }
    let bytes = base64_decode_simple(data_b64);
    if bytes.is_empty() || bytes.len() > CANVAS_VIEW_MAX_BYTES {
        return Err(AutomationError::Io(
            "Canvas view frame exceeded maximum in-memory size limit (4 MiB)".into(),
        ));
    }
    let (img_w, img_h) = parse_image_dimensions(&bytes);
    if img_w == 0
        || img_h == 0
        || img_w > CANVAS_VIEW_MAX_WIDTH * 4
        || img_h > CANVAS_VIEW_MAX_HEIGHT * 4
    {
        return Err(AutomationError::Io(
            "Invalid canvas frame dimensions".into(),
        ));
    }
    let sha = sha256_hex(&bytes);
    Ok(json!({
        "mime_type": format!("image/{fmt}"),
        "width": img_w,
        "height": img_h,
        "bytes_len": bytes.len(),
        "sha256": sha,
        "data_base64": data_b64,
        "canvas_node_id": probe.canvas_node_id,
        "region": {
            "x": probe.clip_x,
            "y": probe.clip_y,
            "width": w,
            "height": h
        },
        "disk_output": false,
        "recorded": false,
        "grant_consumed": true
    }))
}

/// Probe a specific connected, enabled `<input type="file">` target (piercing open shadow roots).
pub fn probe_file_input<S: HostCommandSender + ?Sized>(
    bridge: &LiveCdpBridge,
    sender: &S,
    view_id: u64,
    ref_id: Option<&str>,
    selector: Option<&str>,
    name: Option<&str>,
) -> Result<FileInputProbe, AutomationError> {
    let opts = json!({
        "ref": ref_id,
        "selector": selector.unwrap_or("input[type=\"file\"]"),
        "name": name,
    });
    let js = format!(
        r#"(function(o) {{
          const key = Symbol.for('omasium.liveDom.v1');
          const state = document[key] ||= {{
            ids: new WeakMap(), refs: new WeakMap(), next: 0, nextRef: 0,
            byId: new Map(), cleanup: new FinalizationRegistry(id => state.byId.delete(id))
          }};
          function idOf(el) {{
            if (!state.ids.has(el)) {{
              const id = 'n' + performance.timeOrigin + '_' + (++state.next);
              state.ids.set(el, id);
              state.byId.set(id, new WeakRef(el));
              state.cleanup.register(el, id);
            }}
            return state.ids.get(el);
          }}
          const norm = s => (s || '').replace(/\s+/g, ' ').trim();
          function labelOf(el) {{
            const aria = norm(el.getAttribute('aria-label'));
            if (aria) return aria;
            if (el.labels && el.labels.length) {{
              const t = Array.from(el.labels, l => norm(l.innerText || l.textContent)).filter(Boolean).join(' ');
              if (t) return t;
            }}
            const p = el.closest && el.closest('label');
            if (p && norm(p.textContent)) return norm(p.textContent);
            return norm(el.getAttribute('name') || el.id || 'File input');
          }}
          function queryDeep(root, selector, out) {{
            for (const el of root.querySelectorAll(selector)) out.push(el);
            for (const el of root.querySelectorAll('*')) {{
              if (el.shadowRoot) queryDeep(el.shadowRoot, selector, out);
            }}
          }}
          let el = null;
          if (o.ref) {{
            for (const weak of state.byId.values()) {{
              const cand = weak.deref();
              if (cand && cand.isConnected && state.refs.get(cand) === o.ref) {{ el = cand; break; }}
            }}
          }} else {{
            const matches = [];
            try {{ queryDeep(document, o.selector, matches); }} catch (e) {{
              return JSON.stringify({{ ok: false, error: 'Invalid CSS selector' }});
            }}
            let files = matches.filter(c => c.isConnected && c.tagName.toLowerCase() === 'input' && (c.getAttribute('type') || '').toLowerCase() === 'file');
            if (o.name) {{
              const wanted = norm(o.name).toLowerCase();
              files = files.filter(c => labelOf(c).toLowerCase().includes(wanted));
            }}
            if (files.length === 1) el = files[0];
            else if (files.length > 1) return JSON.stringify({{ ok: false, error: 'Multiple <input type="file"> elements matched; specify selector, ref, or name' }});
          }}
          if (!el || !el.isConnected) return JSON.stringify({{ ok: false, error: 'Target <input type="file"> element not found' }});
          if (el.tagName.toLowerCase() !== 'input' || (el.getAttribute('type') || '').toLowerCase() !== 'file') {{
            return JSON.stringify({{ ok: false, error: 'Target element is not an <input type="file">' }});
          }}
          if (el.matches(':disabled') || el.closest('[inert],[aria-disabled="true"]')) {{
            return JSON.stringify({{ ok: false, error: 'Target <input type="file"> is disabled' }});
          }}
          return JSON.stringify({{
            ok: true,
            element_node_id: idOf(el),
            input_label: labelOf(el).slice(0, 140),
            accept_hint: norm(el.getAttribute('accept')).slice(0, 120)
          }});
        }})({opts})"#
    );
    let reply = bridge
        .call(
            sender,
            view_id,
            "Runtime.evaluate",
            json!({ "expression": js, "returnByValue": true, "awaitPromise": false }),
            None,
            Duration::from_secs(3),
        )
        .map_err(AutomationError::Io)?;
    let raw = reply
        .pointer("/result/value")
        .and_then(Value::as_str)
        .ok_or_else(|| AutomationError::Io("File input probe did not return JSON".into()))?;
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|e| AutomationError::Io(format!("File input probe JSON parse failed: {e}")))?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("File input unavailable");
        return Err(AutomationError::InvalidLocator(msg.to_owned()));
    }
    let element_node_id = parsed["element_node_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if element_node_id.is_empty() {
        return Err(AutomationError::InvalidLocator(
            "Target <input type=\"file\"> node identity unavailable".into(),
        ));
    }
    Ok(FileInputProbe {
        element_node_id,
        input_label: parsed["input_label"]
            .as_str()
            .unwrap_or("File input")
            .to_owned(),
        accept_hint: parsed["accept_hint"].as_str().unwrap_or("").to_owned(),
    })
}

/// Attach a single human-approved regular file to the exact bound `<input type="file">`
/// element via in-process CDP `DOM.setFileInputFiles`. Never exposes host filesystem paths.
pub fn attach_single_file_via_cdp<S: HostCommandSender + ?Sized>(
    bridge: &LiveCdpBridge,
    sender: &S,
    view_id: u64,
    element_node_id: &str,
    file: &ValidatedLocalFile,
) -> Result<Value, AutomationError> {
    let find = LiveCdpPageBackend::<HostSender>::find_element_script(element_node_id);
    let resolve_js = format!(
        r#"(() => {{
          {find}
          if (!el || !el.isConnected || el.tagName.toLowerCase() !== 'input' || (el.getAttribute('type') || '').toLowerCase() !== 'file' || el.matches(':disabled')) {{
            return null;
          }}
          return el;
        }})()"#
    );
    let obj_reply = bridge
        .call(
            sender,
            view_id,
            "Runtime.evaluate",
            json!({ "expression": resolve_js, "returnByValue": false, "awaitPromise": false }),
            None,
            Duration::from_secs(3),
        )
        .map_err(AutomationError::Io)?;
    let object_id = obj_reply
        .pointer("/result/objectId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AutomationError::Io(
                "Bound <input type=\"file\"> is no longer connected or enabled".into(),
            )
        })?;
    let path_str = file
        .canonical_path
        .to_str()
        .ok_or_else(|| AutomationError::Unsupported("File path is not valid UTF-8".into()))?;
    bridge
        .call(
            sender,
            view_id,
            "DOM.setFileInputFiles",
            json!({
                "objectId": object_id,
                "files": [path_str]
            }),
            None,
            Duration::from_secs(5),
        )
        .map_err(AutomationError::Io)?;

    // Verify attachment & emit change/input readback without returning full local path.
    let verify_js = format!(
        r#"(() => {{
          {find}
          if (!el || !el.files || el.files.length !== 1) return JSON.stringify({{ ok: false }});
          const f = el.files[0];
          return JSON.stringify({{ ok: true, name: f.name || '', size: Number(f.size || 0) }});
        }})()"#
    );
    let verify_reply = bridge
        .call(
            sender,
            view_id,
            "Runtime.evaluate",
            json!({ "expression": verify_js, "returnByValue": true, "awaitPromise": false }),
            None,
            Duration::from_secs(2),
        )
        .map_err(AutomationError::Io)?;
    let verified = verify_reply
        .pointer("/result/value")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or_else(|| json!({ "ok": false }));
    if verified.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(AutomationError::Io(
            "Browser did not confirm attached file on target input".into(),
        ));
    }
    Ok(json!({
        "attached": true,
        "element_node_id": element_node_id,
        "file_name": file.file_name,
        "size_bytes": file.size_bytes,
        "grant_consumed": true
    }))
}

/// Returns `true` when `action` is an async live CDP automation action handled by [`spawn_live_automation_action`].
#[must_use]
pub fn is_live_automation_action(action: &str) -> bool {
    matches!(
        action,
        "page.snapshot"
            | "page.read_text"
            | "page.select_option"
            | "page.screenshot"
            | "page.click"
            | "page.fill"
            | "page.press"
            | "page.wait"
            | "page.eval"
            | "page.extract_markdown"
            | "workflow.run"
    )
}

/// Execute a live CDP automation action on a background thread and send its [`ActionResponse`]
/// to `reply_tx` without ever blocking GPUI's foreground render loop.
#[allow(clippy::too_many_arguments)]
pub fn spawn_live_automation_action(
    caller: CallerIdentity,
    req: ActionRequest,
    target: LiveTabTarget,
    bridge: Arc<LiveCdpBridge>,
    sender: HostSender,
    workflows_dir: Option<PathBuf>,
    reply_tx: mpsc::SyncSender<ActionResponse>,
    on_complete: Option<Box<dyn FnOnce() + Send>>,
) {
    std::thread::Builder::new()
        .name("omasium-automation-worker".into())
        .spawn(move || {
            let backend = LiveCdpPageBackend::new(bridge, sender, target.clone());
            let resp = execute_automation_request(
                &caller,
                &req,
                &target,
                backend,
                workflows_dir.as_deref(),
            );
            let _ = reply_tx.send(resp);
            if let Some(hook) = on_complete {
                hook();
            }
        })
        .expect("spawn automation worker thread");
}

/// Pure, testable dispatcher driving [`PageBackend`] + [`ActionabilityEngine`] + `run_lua_workflow`.
pub fn execute_automation_request<B: PageBackend + Send + 'static>(
    caller: &CallerIdentity,
    req: &ActionRequest,
    target: &LiveTabTarget,
    mut backend: B,
    workflows_dir: Option<&std::path::Path>,
) -> ActionResponse {
    if target.is_private && !caller.is_owner() {
        return ActionResponse::err(
            req,
            ActionStatus::Denied,
            "private_window_forbidden",
            "external clients cannot automate Private windows",
        );
    }

    if req
        .target
        .document_id
        .is_some_and(|id| id != target.document_revision)
    {
        return ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "document_changed",
            "Reload the target before continuing",
        );
    }
    let timeout_ms = req
        .args
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .or(req.timeout_ms)
        .unwrap_or(5_000)
        .clamp(100, 30_000);
    let force = req
        .args
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let opts = ActionOptions {
        timeout_ms,
        poll_interval_ms: 25,
        force,
        trial: false,
    };
    let cancel = CancelToken::new();

    match req.action.as_str() {
        "page.screenshot" => {
            if !caller.is_owner() || target.is_private {
                return ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "owner_only",
                    "Requires an ordinary owner tab",
                );
            }
            let Ok(options) = serde_json::from_value::<ScreenshotOptions>(req.args.clone()) else {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_capture",
                    "Invalid capture options",
                );
            };
            if !options
                .path
                .as_deref()
                .is_some_and(|s| std::path::Path::new(s).is_absolute())
                || !matches!(options.format.as_str(), "png" | "jpeg")
            {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_capture",
                    "Choose a new absolute file path and png or jpeg",
                );
            }
            match backend.capture_screenshot(&target.tab_id, &options) {
                Ok(artifact) => ActionResponse::ok(req, json!(artifact)),
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.canvas_view" => {
            if req.args.get("path").is_some() {
                return ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "disk_output_forbidden",
                    "page.canvas_view is strictly in-memory with no disk output",
                );
            }
            ActionResponse::err(
                req,
                ActionStatus::Denied,
                "canvas_consent_required",
                "Explicit per-canvas human consent in Omasium is required for page.canvas_view",
            )
        }
        "page.choose_file" => {
            if req.args.get("path").is_some()
                || req.args.get("paths").is_some()
                || req.args.get("file").is_some()
                || req.args.get("files").is_some()
            {
                return ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "arbitrary_file_access_forbidden",
                    "page.choose_file never accepts client-supplied paths; the browser owner must pick one file in Omasium",
                );
            }
            ActionResponse::err(
                req,
                ActionStatus::Denied,
                "file_picker_consent_required",
                "Explicit one-file human picker consent in Omasium is required for page.choose_file",
            )
        }
        "page.snapshot" => {
            let number = |key: &str, default: usize| {
                req.args.get(key).map_or(Some(default), |v| {
                    v.as_u64().and_then(|n| usize::try_from(n).ok())
                })
            };
            let (Some(offset), Some(limit @ 1..=500)) = (number("offset", 0), number("limit", 240))
            else {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_pagination",
                    "Use a nonnegative offset and a limit of 1 to 500",
                );
            };
            let selector = req.args.get("selector").and_then(Value::as_str);
            if req.args.get("selector").is_some()
                && selector.is_none_or(|s| s.trim().is_empty() || s.len() > 4096)
            {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_selector",
                    "Use a CSS selector for the snapshot root",
                );
            }
            match backend.snapshot_page(&target.tab_id, offset, limit, selector) {
                Ok((snap, total)) => {
                    let (compact, next) = snap.paged_text(offset, total);
                    ActionResponse::ok(
                        req,
                        json!({
                            "tab_id":snap.tab_id,"url":snap.url,"title":snap.title,
                            "document_revision":snap.document_revision,"node_count":snap.nodes.len(),
                            "offset":offset,"limit":limit,"total_nodes":total,"has_more":next.is_some(),
                            "truncated":next.is_some(),"truncation_reason":next.map(|_| "node_limit"),
                            "next_offset":next,"compact":compact,"nodes":snap.nodes
                        }),
                    )
                }
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.read_text" => {
            let scope = req
                .args
                .get("scope")
                .and_then(Value::as_str)
                .unwrap_or("document");
            if !matches!(scope, "document" | "main" | "dialog") {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_scope",
                    "Use scope 'document', 'main', or 'dialog'",
                );
            }
            let selector = req.args.get("selector").and_then(Value::as_str);
            if req.args.get("selector").is_some()
                && selector.is_none_or(|s| s.trim().is_empty() || s.len() > 4096)
            {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_selector",
                    "Use a non-empty CSS selector up to 4096 bytes",
                );
            }
            let ref_id = match req.args.get("ref") {
                Some(v) => match v.as_str().map(normalize_snapshot_ref) {
                    Some(Ok(norm)) => Some(norm),
                    Some(Err(err)) => return automation_err_response(req, err),
                    None => {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "invalid_ref",
                            "Parameter 'ref' must be a snapshot ref such as @e4",
                        );
                    }
                },
                None => None,
            };
            let number = |key: &str, default: usize| {
                req.args.get(key).map_or(Some(default), |v| {
                    v.as_u64().and_then(|n| usize::try_from(n).ok())
                })
            };
            let (Some(offset), Some(max_chars @ 256..=32_768)) =
                (number("offset", 0), number("max_chars", 12_000))
            else {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_pagination",
                    "Use a nonnegative offset and max_chars between 256 and 32768",
                );
            };
            let query = json!({
                "scope": scope,
                "selector": selector,
                "ref": ref_id,
            });
            match backend.read_scoped_text(&target.tab_id, &query) {
                Ok(mut payload) => {
                    let full_text = payload
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let chars: Vec<char> = full_text.chars().collect();
                    let total_chars = chars.len();
                    let start = offset.min(total_chars);
                    let end = start.saturating_add(max_chars).min(total_chars);
                    let page_text: String = chars[start..end].iter().collect();
                    let next_offset = (end < total_chars).then_some(end);
                    let raw_url = payload
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or(&target.url)
                        .to_owned();
                    let safe_url = redact_url_origin_path(&raw_url);
                    let safe_origin = redact_url_origin(&raw_url);
                    payload["tab_id"] = json!(target.tab_id);
                    payload["document_revision"] = json!(target.document_revision);
                    payload["url"] = json!(safe_url);
                    payload["origin"] = json!(safe_origin);
                    payload["text"] = json!(page_text);
                    payload["offset"] = json!(start);
                    payload["max_chars"] = json!(max_chars);
                    payload["total_chars"] = json!(total_chars);
                    payload["has_more"] = json!(next_offset.is_some());
                    payload["truncated"] = json!(
                        next_offset.is_some()
                            || payload.get("truncated_by_nodes").and_then(Value::as_bool)
                                == Some(true)
                    );
                    payload["next_offset"] = json!(next_offset);
                    ActionResponse::ok(req, payload)
                }
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.select_option" => {
            let Some(raw_label) = req.args.get("label").and_then(Value::as_str) else {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "missing_parameter",
                    "page.select_option requires string parameter 'label'",
                );
            };
            let wanted_label = normalize_ws(raw_label);
            if wanted_label.is_empty() {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_parameter",
                    "page.select_option requires a non-empty option 'label'",
                );
            }
            let locator = match parse_locator_from_args(&req.args) {
                Ok(l) => l,
                Err(err) => return automation_err_response(req, err),
            };
            let outcome = match ActionabilityEngine::ensure_actionable(
                &mut backend,
                &target.tab_id,
                &locator,
                ActionKind::WaitFor(WaitState::Visible),
                &opts,
                &cancel,
            ) {
                Ok(o) => o,
                Err(err) => return automation_err_response(req, err),
            };
            match backend.select_option(&target.tab_id, &outcome.target, &wanted_label) {
                Ok(result) => ActionResponse::ok(req, result),
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.click" => {
            let locator = match parse_locator_from_args(&req.args) {
                Ok(l) => l,
                Err(err) => return automation_err_response(req, err),
            };
            match ActionabilityEngine::click(&mut backend, &target.tab_id, &locator, &opts, &cancel)
            {
                Ok(outcome) => ActionResponse::ok(
                    req,
                    json!({
                        "clicked": true,
                        "node_id": outcome.target.node_id,
                        "frame_id": outcome.target.frame_id,
                        "locator": outcome.target.locator_summary,
                        "point": outcome.target.point,
                        "frames_observed": outcome.frames_observed,
                        "activation_mode": backend.last_click_activation_mode(),
                    }),
                ),
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.fill" => {
            let Some(value) = req.args.get("value").and_then(Value::as_str) else {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "missing_parameter",
                    "page.fill requires string parameter 'value'",
                );
            };
            let locator = match parse_locator_from_args(&req.args) {
                Ok(l) => l,
                Err(err) => return automation_err_response(req, err),
            };
            match ActionabilityEngine::fill(
                &mut backend,
                &target.tab_id,
                &locator,
                value,
                &opts,
                &cancel,
            ) {
                Ok(outcome) => ActionResponse::ok(
                    req,
                    json!({
                        "filled": true,
                        "node_id": outcome.target.node_id,
                        "locator": outcome.target.locator_summary,
                        "frames_observed": outcome.frames_observed,
                    }),
                ),
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.press" => {
            let Some(key) = req.args.get("key").and_then(Value::as_str) else {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "missing_parameter",
                    "page.press requires string parameter 'key'",
                );
            };
            // Never turn a malformed explicit locator into an untargeted key.
            let locator = if [
                "ref",
                "locator",
                "selector",
                "role",
                "label",
                "placeholder",
                "text",
                "name",
            ]
            .iter()
            .any(|field| req.args.get(field).is_some())
            {
                match parse_locator_from_args(&req.args) {
                    Ok(locator) => locator,
                    Err(err) => return automation_err_response(req, err),
                }
            } else {
                Locator::from_css(":focus")
            };
            match ActionabilityEngine::press(
                &mut backend,
                &target.tab_id,
                &locator,
                key,
                &opts,
                &cancel,
            ) {
                Ok(outcome) => ActionResponse::ok(
                    req,
                    json!({
                        "pressed": key,
                        "node_id": outcome.target.node_id,
                    }),
                ),
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.origin" => match backend.tab_meta(&target.tab_id) {
            Ok(meta) => ActionResponse::ok(
                req,
                json!({
                    "tab_id": target.tab_id,
                    "origin": redact_url_origin(&meta.url),
                    "redacted": false,
                    "private_step_active": false,
                    "handoff_state": "ready",
                }),
            ),
            Err(err) => automation_err_response(req, err),
        },
        "page.wait" => {
            if super::broker_bridge::is_origin_only_wait_request(req) {
                let expected = match req.args.get("origin") {
                    Some(v) => match v
                        .as_str()
                        .map(super::broker_bridge::normalize_origin_predicate)
                    {
                        Some(Ok(norm)) => Some(norm),
                        Some(Err(msg)) => {
                            return ActionResponse::err(
                                req,
                                ActionStatus::Unsupported,
                                "invalid_origin",
                                msg,
                            );
                        }
                        None => {
                            return ActionResponse::err(
                                req,
                                ActionStatus::Unsupported,
                                "invalid_origin",
                                "Parameter 'origin' must be a string",
                            );
                        }
                    },
                    None => None,
                };
                let excluded = match req.args.get("origin_not") {
                    Some(v) => match v
                        .as_str()
                        .map(super::broker_bridge::normalize_origin_predicate)
                    {
                        Some(Ok(norm)) => Some(norm),
                        Some(Err(msg)) => {
                            return ActionResponse::err(
                                req,
                                ActionStatus::Unsupported,
                                "invalid_origin",
                                msg,
                            );
                        }
                        None => {
                            return ActionResponse::err(
                                req,
                                ActionStatus::Unsupported,
                                "invalid_origin",
                                "Parameter 'origin_not' must be a string",
                            );
                        }
                    },
                    None => None,
                };
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                loop {
                    match backend.tab_meta(&target.tab_id) {
                        Ok(meta) => {
                            let current_origin = redact_url_origin(&meta.url);
                            let is_web = current_origin.starts_with("http://")
                                || current_origin.starts_with("https://");
                            let ok_expected = expected
                                .as_deref()
                                .is_none_or(|exp| current_origin.eq_ignore_ascii_case(exp));
                            let ok_excluded = excluded.as_deref().is_none_or(|exc| {
                                is_web && !current_origin.eq_ignore_ascii_case(exc)
                            });
                            if ok_expected && ok_excluded {
                                return ActionResponse::ok(
                                    req,
                                    json!({
                                        "matched": true,
                                        "tab_id": target.tab_id,
                                        "origin": current_origin,
                                        "redacted": false,
                                        "private_step_active": false,
                                        "handoff_state": "ready",
                                    }),
                                );
                            }
                            if Instant::now() < deadline {
                                backend.advance_frame(&target.tab_id);
                                std::thread::sleep(Duration::from_millis(15));
                            } else {
                                let mut clauses = Vec::new();
                                if let Some(exp) = &expected {
                                    clauses.push(format!("origin '{exp}'"));
                                }
                                if let Some(exc) = &excluded {
                                    clauses.push(format!("origin leaving '{exc}'"));
                                }
                                return ActionResponse::err(
                                    req,
                                    ActionStatus::Timeout,
                                    "wait_timeout",
                                    format!(
                                        "timed out waiting for {} (current origin: '{}')",
                                        clauses.join(" and "),
                                        current_origin
                                    ),
                                );
                            }
                        }
                        Err(err) => return automation_err_response(req, err),
                    }
                }
            }
            if let Some(url_pattern) = req.args.get("url").and_then(Value::as_str) {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                loop {
                    match backend.tab_meta(&target.tab_id) {
                        Ok(meta) if meta.url.contains(url_pattern) => {
                            let safe_route = redact_url_origin_path(&meta.url);
                            let safe_origin = redact_url_origin(&meta.url);
                            let reported_url = if caller.is_owner() {
                                meta.url
                            } else {
                                safe_route.clone()
                            };
                            return ActionResponse::ok(
                                req,
                                json!({
                                    "matched": true,
                                    "url": reported_url,
                                    "route": safe_route,
                                    "origin": safe_origin,
                                }),
                            );
                        }
                        Ok(_) if Instant::now() < deadline => {
                            backend.advance_frame(&target.tab_id);
                        }
                        Ok(meta) => {
                            let safe_current = redact_url_origin_path(&meta.url);
                            let safe_pattern = redact_url_pattern(url_pattern);
                            return ActionResponse::err(
                                req,
                                ActionStatus::Timeout,
                                "wait_timeout",
                                format!(
                                    "timed out waiting for URL matching '{safe_pattern}' (current: '{safe_current}')"
                                ),
                            );
                        }
                        Err(err) => return automation_err_response(req, err),
                    }
                }
            }
            let locator = match parse_locator_from_args(&req.args) {
                Ok(l) => l,
                Err(err) => return automation_err_response(req, err),
            };
            match ActionabilityEngine::ensure_actionable(
                &mut backend,
                &target.tab_id,
                &locator,
                ActionKind::WaitFor(WaitState::Visible),
                &opts,
                &cancel,
            ) {
                Ok(outcome) => ActionResponse::ok(
                    req,
                    json!({
                        "matched": true,
                        "node_id": outcome.target.node_id,
                        "locator": outcome.target.locator_summary,
                    }),
                ),
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.eval" => {
            if !caller.is_owner() {
                return ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "owner_only_action",
                    "page.eval is strictly owner-only",
                );
            }
            let Some(expr) = req.args.get("expression").and_then(Value::as_str) else {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "missing_parameter",
                    "page.eval requires string parameter 'expression'",
                );
            };
            match backend.eval_js(&target.tab_id, expr) {
                Ok(val) => ActionResponse::ok(req, json!({ "value": val })),
                Err(err) => automation_err_response(req, err),
            }
        }
        "page.extract_markdown" => {
            let mode = match req.args.get("mode").and_then(Value::as_str) {
                Some("full") => ExtractMode::Full,
                Some("selection") => ExtractMode::Selection,
                _ => ExtractMode::Article,
            };
            let html = match backend.page_html(&target.tab_id) {
                Ok(h) => h,
                Err(err) => return automation_err_response(req, err),
            };
            let meta = backend.tab_meta(&target.tab_id).ok();
            let url = meta.as_ref().map(|m| m.url.as_str()).unwrap_or(&target.url);
            match extract_html(
                &html,
                &ExtractOptions {
                    base_url: Some(url.to_owned()),
                    mode,
                    header: HeaderFormat::None,
                    include_dialogs: matches!(mode, ExtractMode::Full),
                    ..ExtractOptions::default()
                },
            ) {
                Ok(extracted) => ActionResponse::ok(
                    req,
                    json!({
                        "url": url,
                        "title": extracted.document.metadata.title,
                        "markdown": extracted.markdown,
                        "word_count": extracted.report.word_count,
                        "adapter": extracted.report.adapter.as_str(),
                    }),
                ),
                Err(err) => automation_err_response(req, AutomationError::Extract(err.to_string())),
            }
        }
        "workflow.run" => {
            if !caller.is_owner() {
                return ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "owner_only_action",
                    "workflow.run is strictly owner-only",
                );
            }
            let (script_name, source) =
                if let Some(inline) = req.args.get("script").and_then(Value::as_str) {
                    ("inline.lua".to_owned(), inline.to_owned())
                } else if let Some(name) = req.args.get("workflow").and_then(Value::as_str) {
                    let Some(dir) = workflows_dir else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "workflows_dir_unavailable",
                            "workflows directory is not configured",
                        );
                    };
                    match discover_workflows(dir) {
                        Ok(entries) => {
                            let clean = name.strip_prefix("user.").unwrap_or(name);
                            match entries
                                .into_iter()
                                .find(|e| e.name == clean || e.id == name)
                            {
                                Some(entry) => match std::fs::read_to_string(&entry.path) {
                                    Ok(src) => (entry.name, src),
                                    Err(err) => {
                                        return ActionResponse::err(
                                            req,
                                            ActionStatus::Unsupported,
                                            "workflow_read_failed",
                                            err.to_string(),
                                        );
                                    }
                                },
                                None => {
                                    return ActionResponse::err(
                                        req,
                                        ActionStatus::Unsupported,
                                        "workflow_not_found",
                                        format!(
                                            "no workflow named '{name}' found in {}",
                                            dir.display()
                                        ),
                                    );
                                }
                            }
                        }
                        Err(err) => return automation_err_response(req, err),
                    }
                } else {
                    return ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "workflow.run requires 'script' or 'workflow'",
                    );
                };

            let shared_backend: Arc<Mutex<dyn PageBackend>> = Arc::new(Mutex::new(backend));
            let config = LuaWorkflowConfig {
                script_name,
                bound_tab_id: Some(target.tab_id.clone()),
                limits: LuaWorkflowLimits {
                    wall_timeout_ms: timeout_ms,
                    default_action_timeout_ms: timeout_ms.min(5_000),
                    ..LuaWorkflowLimits::default()
                },
                session_id: req.request_id.clone(),
                redact_trace_sensitive: true,
            };
            let authority = SessionAuthority::owner(caller.clone());
            match run_lua_workflow(&source, config, shared_backend, None, authority, cancel) {
                Ok(res) => ActionResponse::ok(
                    req,
                    json!({
                        "value": res.value,
                        "logs": res.logs,
                        "elapsed_ms": res.elapsed_ms,
                        "instructions_estimate": res.instructions_estimate,
                        "actions_recorded": res.trace.actions.len(),
                    }),
                ),
                Err(err) => automation_err_response(req, err),
            }
        }
        other => ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "unknown_automation_action",
            format!("unhandled automation action '{other}'"),
        ),
    }
}

fn automation_err_response(req: &ActionRequest, err: AutomationError) -> ActionResponse {
    let status = err.to_action_status();
    let code = match err {
        AutomationError::SelectionAtRisk(_) => "selection_at_risk",
        AutomationError::InputNotConfirmed => "input_not_confirmed",
        AutomationError::SelectionChanged => "selection_changed",
        AutomationError::DetachedSnapshotRef(_) | AutomationError::StaleSnapshotRef { .. } => {
            "stale_snapshot_ref"
        }
        _ => "automation_error",
    };
    ActionResponse::err(req, status, code, err.to_string())
}

fn map_dom_key_to_cdp(key: &str) -> (&'static str, i32) {
    match key {
        "Enter" => ("Enter", 13),
        "Escape" => ("Escape", 27),
        "Tab" => ("Tab", 9),
        "Backspace" => ("Backspace", 8),
        "Delete" => ("Delete", 46),
        "Space" | " " => ("Space", 32),
        "ArrowUp" => ("ArrowUp", 38),
        "ArrowDown" => ("ArrowDown", 40),
        "ArrowLeft" => ("ArrowLeft", 37),
        "ArrowRight" => ("ArrowRight", 39),
        _ => ("Unidentified", 0),
    }
}

/// Parse real `(width, height)` pixel dimensions from PNG IHDR or JPEG SOF markers.
fn parse_image_dimensions(bytes: &[u8]) -> (u32, u32) {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() >= 24 && bytes[0..8] == PNG_SIG && &bytes[12..16] == b"IHDR" {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return (width, height);
    }

    // JPEG: SOI (0xFF 0xD8) followed by marker segments up to SOF0/SOF2/etc.
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut pos = 2usize;
        while pos < bytes.len() {
            while pos < bytes.len() && bytes[pos] != 0xFF {
                pos += 1;
            }
            while pos < bytes.len() && bytes[pos] == 0xFF {
                pos += 1;
            }
            if pos >= bytes.len() {
                break;
            }
            let marker = bytes[pos];
            pos += 1;
            if marker == 0xD9 || marker == 0xDA {
                // EOI or SOS (start of entropy-coded scan).
                break;
            }
            if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
                continue;
            }
            if pos + 2 > bytes.len() {
                break;
            }
            let seg_len = usize::from(u16::from_be_bytes([bytes[pos], bytes[pos + 1]]));
            if seg_len < 2 || pos + seg_len > bytes.len() {
                break;
            }
            let is_sof = (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
            if is_sof && seg_len >= 7 {
                let height = u32::from(u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]));
                let width = u32::from(u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]));
                return (width, height);
            }
            pos += seg_len;
        }
    }

    (0, 0)
}

/// Pure-Rust RFC 6234 SHA-256 hex digest (zero extra crate dependencies).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (slot, word_bytes) in w.iter_mut().take(16).zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word_bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    format!(
        "{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]
    )
}

fn base64_decode_simple(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => continue,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

#[allow(dead_code)]
pub fn workflows_dir_from_config(config_dir: &std::path::Path) -> PathBuf {
    config_dir.join("workflows")
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_automation::{FakeElement, FakePage, FakePageBackend};
    use omasium_protocol::ActionId;

    fn sample_target() -> LiveTabTarget {
        LiveTabTarget {
            tab_id: "tab_1".to_owned(),
            view_id: 1,
            url: "https://example.test/app".to_owned(),
            title: "Example App".to_owned(),
            document_revision: 1,
            is_private: false,
            profile_name: "Main".to_owned(),
        }
    }

    #[test]
    fn live_events_are_bounded_isolated_and_end_when_the_document_changes() {
        let bridge = Arc::new(LiveCdpBridge::new());
        let make = || {
            LiveCdpPageBackend::with_sender(
                bridge.clone(),
                MockCdpHost::new(bridge.clone(), |_, _, _, _| None),
                sample_target(),
            )
        };
        let mut first = make();
        let mut other = make();
        let id = first.subscribe_events("current").unwrap();
        assert!(other.poll_events_checked("current", id).is_err());
        bridge.navigation(2, 2, "https://other.example/", 1);
        assert!(first.poll_events_checked("current", id).unwrap().is_empty());
        bridge.navigation(1, 2, "https://example.test/next", 2);
        bridge.navigation(1, 3, "https://example.test/later", 3);
        assert!(
            matches!(first.poll_events_checked("current",id).unwrap().as_slice(),[PageEvent::Navigation(n)] if n.document_revision==2)
        );
        assert!(first.poll_events_checked("current", id).is_err());
        first.unsubscribe_events("current", id);
        let id = first.subscribe_events("current").unwrap();
        for n in 0..65 {
            bridge.download(
                1,
                omasium_automation::DownloadEvent {
                    download_id: n.to_string(),
                    url: "https://example.test/".into(),
                    suggested_filename: "test.txt".into(),
                    path: None,
                    bytes_total: 10,
                    mime_type: None,
                    state: "started".into(),
                    timestamp_ms: n,
                },
            );
        }
        assert!(
            first
                .poll_events_checked("current", id)
                .unwrap_err()
                .to_string()
                .contains("overflow")
        );
        drop(first);
        assert!(bridge.events.lock().unwrap().is_empty());
        let id = other.subscribe_events("current").unwrap();
        bridge.fail_view(1, "closed");
        assert!(other.poll_events_checked("current", id).is_err());
    }

    fn fake_backend() -> FakePageBackend {
        let mut page = FakePage::new("tab_1", "https://example.test/app", "Example App").with_html(
            "<html><body><main><h1>Hello</h1><p>Omasium live automation.</p></main></body></html>",
        );
        let mut btn = FakeElement::new("n1", "button", "button");
        btn.name = "Submit".to_owned();
        btn.text = "Submit".to_owned();
        btn.bounding_box = BoundingBox::new(20.0, 20.0, 100.0, 36.0);
        let mut input = FakeElement::new("n2", "input", "textbox");
        input.name = "Search".to_owned();
        input.bounding_box = BoundingBox::new(20.0, 80.0, 240.0, 32.0);
        page.elements.push(btn);
        page.elements.push(input);
        FakePageBackend::with_page(page)
    }

    #[test]
    fn parse_locator_supports_ref_role_selector_and_text() {
        let l1 = parse_locator_from_args(&json!({"ref": "@e4"})).unwrap();
        assert!(matches!(
            l1.segments[0].atom,
            SelectorAtom::SnapshotRef { .. }
        ));
        let l2 = parse_locator_from_args(&json!({"role": "button", "name": "Submit"})).unwrap();
        assert!(matches!(l2.segments[0].atom, SelectorAtom::Role { .. }));
        let l3 = parse_locator_from_args(&json!({"selector": "#login"})).unwrap();
        assert!(matches!(l3.segments[0].atom, SelectorAtom::Css { .. }));
        assert!(parse_locator_from_args(&json!({})).is_err());
    }

    #[test]
    fn cdp_bridge_correlates_replies_and_fails_closed_view() {
        let bridge = LiveCdpBridge::new();
        let (tx, rx) = mpsc::sync_channel(1);
        bridge.pending.lock().unwrap().insert(42, (7, tx));
        bridge.complete(
            42,
            CdpCallReply {
                view_id: 7,
                ok: true,
                result: json!({"ok": 1}),
                error: None,
            },
        );
        let reply = rx.recv_timeout(Duration::from_millis(100)).unwrap();
        assert!(reply.ok);
        assert_eq!(reply.result, json!({"ok": 1}));

        let (tx2, rx2) = mpsc::sync_channel(1);
        bridge.pending.lock().unwrap().insert(43, (7, tx2));
        bridge.fail_view(7, "tab closed");
        let failed = rx2.recv_timeout(Duration::from_millis(100)).unwrap();
        assert!(!failed.ok);
        assert_eq!(failed.error.as_deref(), Some("tab closed"));
    }

    #[test]
    fn snapshot_pages_preserve_refs_boundaries_and_validate_args() {
        let owner = CallerIdentity::Owner {
            pairing_id: "pair-test".into(),
            label: "owner".into(),
        };
        let page = |args: Value| {
            let req = ActionRequest::new("p", ActionId::new("page.snapshot")).with_args(args);
            execute_automation_request(&owner, &req, &sample_target(), fake_backend(), None)
        };
        let first = page(json!({"limit":1})).result.unwrap();
        assert_eq!(first["total_nodes"], 2);
        assert_eq!(first["node_count"], 1);
        assert_eq!(first["next_offset"], 1);
        assert_eq!(first["truncated"], true);
        assert_eq!(first["truncation_reason"], "node_limit");
        assert!(
            first["compact"]
                .as_str()
                .unwrap()
                .starts_with("# truncated=true offset=0 next_offset=1")
        );
        let last = page(json!({"limit":1,"offset":first["next_offset"]}))
            .result
            .unwrap();
        assert_eq!(last["nodes"][0]["ref_id"], "@e2");
        assert_eq!(last["has_more"], false);
        assert_eq!(last["truncated"], false);
        assert!(last["truncation_reason"].is_null());
        assert!(last["next_offset"].is_null());
        let past = page(json!({"offset":10})).result.unwrap();
        assert_eq!(past["node_count"], 0);
        assert_eq!(past["has_more"], false);
        for bad in [
            json!({"limit":0}),
            json!({"limit":501}),
            json!({"offset":-1}),
            json!({"offset":"0"}),
            json!({"selector":"  "}),
        ] {
            assert_eq!(page(bad).status, ActionStatus::Unsupported);
        }
    }

    #[test]
    fn snapshot_click_fill_extract_and_lua_workflow_work_through_dispatcher() {
        let target = sample_target();
        let owner = CallerIdentity::Owner {
            pairing_id: "pair-test".to_owned(),
            label: "owner".to_owned(),
        };

        let snap_req = ActionRequest::new("r1", ActionId::new("page.snapshot"));
        let snap_resp =
            execute_automation_request(&owner, &snap_req, &target, fake_backend(), None);
        assert_eq!(snap_resp.status, ActionStatus::Ok);
        assert_eq!(snap_resp.result.as_ref().unwrap()["node_count"], 2);

        let click_req = ActionRequest::new("r2", ActionId::new("page.click"))
            .with_args(json!({"role": "button", "name": "Submit"}));
        let click_resp =
            execute_automation_request(&owner, &click_req, &target, fake_backend(), None);
        assert_eq!(click_resp.status, ActionStatus::Ok);
        assert_eq!(click_resp.result.as_ref().unwrap()["clicked"], true);

        let fill_req = ActionRequest::new("r3", ActionId::new("page.fill"))
            .with_args(json!({"role": "textbox", "name": "Search", "value": "omasium"}));
        let fill_resp =
            execute_automation_request(&owner, &fill_req, &target, fake_backend(), None);
        assert_eq!(fill_resp.status, ActionStatus::Ok);
        assert_eq!(fill_resp.result.as_ref().unwrap()["filled"], true);

        let md_req = ActionRequest::new("r4", ActionId::new("page.extract_markdown"));
        let md_resp = execute_automation_request(&owner, &md_req, &target, fake_backend(), None);
        assert_eq!(md_resp.status, ActionStatus::Ok);
        assert!(
            md_resp.result.as_ref().unwrap()["markdown"]
                .as_str()
                .unwrap()
                .contains("Omasium live automation")
        );

        let lua_req = ActionRequest::new("r5", ActionId::new("workflow.run")).with_args(json!({
            "script": r#"
                local page = omasium.tab("current")
                local snap = page:snapshot()
                local first = page:snapshot({limit=1})
                assert(first.truncated and first.next_offset == 1 and first.total_nodes == 2)
                local last = page:snapshot({limit=1,offset=first.next_offset})
                assert(not last.truncated and last.nodes[1].ref == snap.nodes[2].ref)
                page:get_by_role("textbox", { name = "Search" }):fill("hello-lua")
                page:get_by_role("button", { name = "Submit" }):click()
                return { title = page:title(), nodes = #snap.nodes }
            "#
        }));
        let lua_resp = execute_automation_request(&owner, &lua_req, &target, fake_backend(), None);
        assert_eq!(lua_resp.status, ActionStatus::Ok, "{lua_resp:?}");
        assert_eq!(
            lua_resp.result.as_ref().unwrap()["value"]["title"],
            "Example App"
        );
        assert_eq!(lua_resp.result.as_ref().unwrap()["value"]["nodes"], 2);
    }

    #[test]
    fn get_by_label_prefers_labeled_control_over_label_element_itself() {
        let nodes = vec![
            RawDomNode {
                ref_id: None,
                node_id: "n1".into(),
                frame_id: None,
                frame_url: None,
                role: "label".into(),
                name: "Pilot Callsign".into(),
                tag: "label".into(),
                text: "Pilot Callsign".into(),
                value: None,
                placeholder: None,
                test_id: None,
                in_shadow_dom: false,
                depth: 0,
                attached: true,
                disabled: false,
                checked: None,
                state: Default::default(),
                bbox: Some(BoundingBox::new(10.0, 10.0, 120.0, 20.0)),
                visibility: ComputedVisibility::default(),
            },
            RawDomNode {
                ref_id: None,
                node_id: "n2".into(),
                frame_id: None,
                frame_url: None,
                role: "textbox".into(),
                name: "Pilot Callsign".into(),
                tag: "input".into(),
                text: String::new(),
                value: Some(String::new()),
                placeholder: Some("Callsign".into()),
                test_id: None,
                in_shadow_dom: false,
                depth: 0,
                attached: true,
                disabled: false,
                checked: None,
                state: Default::default(),
                bbox: Some(BoundingBox::new(10.0, 34.0, 220.0, 32.0)),
                visibility: ComputedVisibility::default(),
            },
        ];
        let seg = LocatorSegment::new(SelectorAtom::Label {
            text: "Pilot Callsign".into(),
            exact: false,
        });
        let matched =
            match_segment_against_nodes(&seg, &nodes, "http://127.0.0.1/stage", 1, None).unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].node_id, "n2");
        assert_eq!(matched[0].role, "textbox");
    }

    type MockCdpHandler =
        dyn Fn(u64, u64, &str, &Value) -> Option<CdpCallReply> + Send + Sync + 'static;

    #[derive(Clone)]
    struct MockCdpHost {
        bridge: Arc<LiveCdpBridge>,
        handler: Arc<MockCdpHandler>,
        recorded: Arc<Mutex<Vec<(u64, String, Value)>>>,
    }

    impl MockCdpHost {
        fn new<F>(bridge: Arc<LiveCdpBridge>, handler: F) -> Self
        where
            F: Fn(u64, u64, &str, &Value) -> Option<CdpCallReply> + Send + Sync + 'static,
        {
            Self {
                bridge,
                handler: Arc::new(handler),
                recorded: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl HostCommandSender for MockCdpHost {
        fn send_host_command(&self, command: &HostCommand) {
            if let HostCommand::ExecuteCdp {
                view_id,
                request_id,
                method,
                params,
                ..
            } = command
            {
                self.recorded
                    .lock()
                    .unwrap()
                    .push((*view_id, method.clone(), params.clone()));
                if let Some(reply) = (self.handler)(*view_id, *request_id, method, params) {
                    self.bridge.complete(*request_id, reply);
                }
            }
        }
    }

    fn base64_encode_test(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 {
                u32::from(chunk[1])
            } else {
                0
            };
            let b2 = if chunk.len() > 2 {
                u32::from(chunk[2])
            } else {
                0
            };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(n & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    #[test]
    fn live_cdp_accepts_events_and_returns_explicit_errors_for_unsupported_routes() {
        let bridge = Arc::new(LiveCdpBridge::new());
        let host = MockCdpHost::new(Arc::clone(&bridge), |_, _, _, _| None);
        let mut backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());

        let subscription = backend.subscribe_events("tab_1").unwrap();
        assert!(
            backend
                .poll_events_checked("tab_1", subscription)
                .unwrap()
                .is_empty()
        );
        backend.unsubscribe_events("tab_1", subscription);
        assert!(backend.poll_events_checked("tab_1", subscription).is_err());
        assert!(matches!(
            backend.add_route(
                "tab_1",
                UrlPattern::parse("https://example.test/*").unwrap(),
                RouteHandler::Static(RouteAction::abort(
                    omasium_automation::AbortReason::BlockedByClient,
                )),
            ),
            Err(AutomationError::Unsupported(ref msg)) if msg.contains("omasium-cef")
        ));
        assert!(matches!(
            backend.dispatch_network_request(
                "tab_1",
                NetworkRequest {
                    request_id: "req-1".into(),
                    method: "GET".into(),
                    url: "https://example.test/api".into(),
                    headers: std::collections::BTreeMap::new(),
                    post_data: None,
                    resource_type: "fetch".into(),
                    frame_id: "main".into(),
                    timestamp_ms: 0,
                },
            ),
            Err(AutomationError::Unsupported(ref msg)) if msg.contains("omasium-cef")
        ));
        assert!(matches!(
            backend.complete_pending_route(
                "tab_1",
                99,
                RouteAction::continue_with(None, std::collections::BTreeMap::new()),
            ),
            Err(AutomationError::Unsupported(ref msg)) if msg.contains("omasium-cef")
        ));

        // Unknown tab still reports UnknownTab before Unsupported.
        assert!(matches!(
            backend.subscribe_events("unknown_tab"),
            Err(AutomationError::UnknownTab(_))
        ));
    }

    #[test]
    fn live_cdp_goto_rejects_error_text_without_corrupting_target_state() {
        let bridge = Arc::new(LiveCdpBridge::new());
        let host = MockCdpHost::new(Arc::clone(&bridge), |view_id, _, method, _| {
            assert_eq!(method, "Page.navigate");
            Some(CdpCallReply {
                view_id,
                ok: true,
                result: json!({
                    "frameId": "main",
                    "errorText": "net::ERR_NAME_NOT_RESOLVED"
                }),
                error: None,
            })
        });
        let initial = sample_target();
        let mut backend = LiveCdpPageBackend::with_sender(bridge, host, initial.clone());

        let err = backend
            .goto("tab_1", "https://nonexistent.invalid/")
            .unwrap_err();
        assert!(matches!(
            err,
            AutomationError::Io(ref msg) if msg.contains("navigation failed: net::ERR_NAME_NOT_RESOLVED")
        ));
        assert_eq!(backend.target().url, initial.url);
        assert_eq!(backend.target().title, initial.title);
        assert_eq!(
            backend.target().document_revision,
            initial.document_revision
        );
    }

    #[test]
    fn live_cdp_goto_correlates_committed_url_title_and_real_http_status() {
        let bridge = Arc::new(LiveCdpBridge::new());
        let eval_step = Arc::new(AtomicU64::new(0));
        let eval_step_c = Arc::clone(&eval_step);
        let host = MockCdpHost::new(Arc::clone(&bridge), move |view_id, _, method, _| {
            if method == "Page.navigate" {
                return Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({ "frameId": "main" }),
                    error: None,
                });
            }
            if method == "Runtime.evaluate" {
                let step = eval_step_c.fetch_add(1, Ordering::SeqCst);
                let payload = match step {
                    // 1st navigation: stale previous URL, then loading, then committed 200 redirect.
                    0 => json!({
                        "readyState": "complete",
                        "href": "https://example.test/app",
                        "title": "Example App",
                        "responseStatus": 200
                    }),
                    1 => json!({
                        "readyState": "loading",
                        "href": "https://docs.omasium.dev/start",
                        "title": "",
                        "responseStatus": 0
                    }),
                    2 => json!({
                        "readyState": "interactive",
                        "href": "https://docs.omasium.dev/start/welcome",
                        "title": "Omasium Docs",
                        "responseStatus": 200
                    }),
                    // 2nd navigation: non-HTTP scheme where responseStatus is unavailable (0).
                    3 => json!({
                        "readyState": "complete",
                        "href": "data:text/html,hi",
                        "title": "",
                        "responseStatus": 0
                    }),
                    // 3rd navigation: HTTP 404 committed page.
                    4 => json!({
                        "readyState": "complete",
                        "href": "https://docs.omasium.dev/missing",
                        "title": "Not Found",
                        "responseStatus": 404
                    }),
                    // 4th navigation: stays stuck loading -> must timeout without mutating state.
                    _ => json!({
                        "readyState": "loading",
                        "href": "",
                        "title": "",
                        "responseStatus": 0
                    }),
                };
                return Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({ "result": { "value": payload.to_string() } }),
                    error: None,
                });
            }
            None
        });

        let mut backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());

        let nav1 = backend
            .goto("tab_1", "https://docs.omasium.dev/start")
            .unwrap();
        assert_eq!(nav1.url, "https://docs.omasium.dev/start/welcome");
        assert_eq!(nav1.title, "Omasium Docs");
        assert_eq!(nav1.http_status, 200);
        assert_eq!(nav1.document_revision, 2);
        assert_eq!(
            backend.target().url,
            "https://docs.omasium.dev/start/welcome"
        );
        assert_eq!(backend.target().title, "Omasium Docs");

        let nav2 = backend.goto("tab_1", "data:text/html,hi").unwrap();
        assert_eq!(nav2.url, "data:text/html,hi");
        assert_eq!(nav2.http_status, 0);
        assert_eq!(nav2.document_revision, 3);

        let nav3 = backend
            .goto("tab_1", "https://docs.omasium.dev/missing")
            .unwrap();
        assert_eq!(nav3.url, "https://docs.omasium.dev/missing");
        assert_eq!(nav3.title, "Not Found");
        assert_eq!(nav3.http_status, 404);
        assert_eq!(nav3.document_revision, 4);

        let timeout_err = backend
            .goto_with_deadline(
                "tab_1",
                "https://docs.omasium.dev/hang",
                Duration::from_millis(60),
                Duration::from_millis(10),
            )
            .unwrap_err();
        assert!(matches!(timeout_err, AutomationError::Timeout { .. }));
        assert_eq!(backend.target().url, "https://docs.omasium.dev/missing");
        assert_eq!(backend.target().document_revision, 4);
    }

    #[test]
    fn live_cdp_capture_screenshot_parses_png_and_jpeg_dimensions_and_computes_real_sha256() {
        // RFC 6234 / FIPS 180-4 SHA-256 reference vectors.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );

        // Minimal valid PNG signature + IHDR chunk (1280x720).
        let mut png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png_bytes.extend_from_slice(&13u32.to_be_bytes());
        png_bytes.extend_from_slice(b"IHDR");
        png_bytes.extend_from_slice(&1280u32.to_be_bytes());
        png_bytes.extend_from_slice(&720u32.to_be_bytes());
        png_bytes.extend_from_slice(&[8, 6, 0, 0, 0]); // bit depth, color type, comp, filter, interlace
        png_bytes.extend_from_slice(&[0, 0, 0, 0]); // dummy CRC

        // Minimal JPEG with APP0 + SOF0 (640x480).
        let mut jpeg_sof0 = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, // APP0 (len=4)
            0xFF, 0xC0, 0x00, 0x0B, 0x08, // SOF0 (len=11, precision=8)
        ];
        jpeg_sof0.extend_from_slice(&480u16.to_be_bytes()); // height
        jpeg_sof0.extend_from_slice(&640u16.to_be_bytes()); // width
        jpeg_sof0.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9]);

        // Minimal progressive JPEG with SOF2 (1920x1080).
        let mut jpeg_sof2 = vec![0xFF, 0xD8, 0xFF, 0xC2, 0x00, 0x0B, 0x08];
        jpeg_sof2.extend_from_slice(&1080u16.to_be_bytes());
        jpeg_sof2.extend_from_slice(&1920u16.to_be_bytes());
        jpeg_sof2.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9]);
        assert_eq!(parse_image_dimensions(&jpeg_sof2), (1920, 1080));

        let png_b64 = base64_encode_test(&png_bytes);
        let jpeg_b64 = base64_encode_test(&jpeg_sof0);

        let bridge = Arc::new(LiveCdpBridge::new());
        let host = MockCdpHost::new(Arc::clone(&bridge), move |view_id, _, method, params| {
            assert_eq!(method, "Page.captureScreenshot");
            let data = if params.get("format").and_then(Value::as_str) == Some("jpeg") {
                jpeg_b64.clone()
            } else {
                png_b64.clone()
            };
            Some(CdpCallReply {
                view_id,
                ok: true,
                result: json!({ "data": data }),
                error: None,
            })
        });
        let mut backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());

        let png_shot = backend
            .capture_screenshot(
                "tab_1",
                &ScreenshotOptions {
                    selector: None,
                    format: "png".into(),
                    full_page: false,
                    path: None,
                },
            )
            .unwrap();
        assert_eq!(png_shot.mime_type, "image/png");
        assert_eq!(png_shot.width, 1280);
        assert_eq!(png_shot.height, 720);
        assert_eq!(png_shot.bytes, png_bytes);
        assert_eq!(png_shot.bytes_len, png_bytes.len());
        assert_eq!(png_shot.sha256.len(), 64);
        assert_eq!(png_shot.sha256, sha256_hex(&png_bytes));

        let jpeg_shot = backend
            .capture_screenshot(
                "tab_1",
                &ScreenshotOptions {
                    selector: None,
                    format: "jpeg".into(),
                    full_page: false,
                    path: None,
                },
            )
            .unwrap();
        assert_eq!(jpeg_shot.mime_type, "image/jpeg");
        assert_eq!(jpeg_shot.width, 640);
        assert_eq!(jpeg_shot.height, 480);
        assert_eq!(jpeg_shot.sha256, sha256_hex(&jpeg_sof0));
    }

    #[test]
    fn live_cdp_bridge_fail_view_and_fail_all_pending_unblock_inflight_calls_immediately() {
        let bridge = Arc::new(LiveCdpBridge::new());
        let host = MockCdpHost::new(Arc::clone(&bridge), |_, _, _, _| None);

        // 1. `fail_view` unblocks view 10 immediately while leaving view 20 pending.
        let b1 = Arc::clone(&bridge);
        let h1 = host.clone();
        let t1 = std::thread::spawn(move || {
            let started = Instant::now();
            let res = b1.call(
                &h1,
                10,
                "Page.navigate",
                json!({}),
                None,
                Duration::from_secs(10),
            );
            (res, started.elapsed())
        });

        let b2 = Arc::clone(&bridge);
        let h2 = host.clone();
        let t2 = std::thread::spawn(move || {
            b2.call(
                &h2,
                20,
                "Runtime.evaluate",
                json!({}),
                None,
                Duration::from_secs(10),
            )
        });

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while bridge.pending.lock().unwrap().len() < 2 {
            assert!(
                Instant::now() < wait_deadline,
                "timed out waiting for pending calls"
            );
            std::thread::sleep(Duration::from_millis(2));
        }

        bridge.fail_view(10, "view closed");
        let (res1, elapsed1) = t1.join().unwrap();
        assert_eq!(res1.unwrap_err(), "view closed");
        assert!(
            elapsed1 < Duration::from_secs(2),
            "fail_view did not unblock immediately: {elapsed1:?}"
        );

        // View 20 must still be pending and completable.
        let req20 = {
            let guard = bridge.pending.lock().unwrap();
            assert_eq!(guard.len(), 1);
            *guard.keys().next().unwrap()
        };
        bridge.complete(
            req20,
            CdpCallReply {
                view_id: 20,
                ok: true,
                result: json!({ "alive": true }),
                error: None,
            },
        );
        assert_eq!(t2.join().unwrap().unwrap(), json!({ "alive": true }));

        // 2. `fail_all_pending` immediately unblocks in-flight calls across all views.
        let b3 = Arc::clone(&bridge);
        let h3 = host.clone();
        let t3 = std::thread::spawn(move || {
            let started = Instant::now();
            let res = b3.call(
                &h3,
                30,
                "Page.navigate",
                json!({}),
                None,
                Duration::from_secs(10),
            );
            (res, started.elapsed())
        });
        let b4 = Arc::clone(&bridge);
        let h4 = host.clone();
        let t4 = std::thread::spawn(move || {
            let started = Instant::now();
            let res = b4.call(
                &h4,
                40,
                "Runtime.evaluate",
                json!({}),
                None,
                Duration::from_secs(10),
            );
            (res, started.elapsed())
        });

        let wait_deadline2 = Instant::now() + Duration::from_secs(2);
        while bridge.pending.lock().unwrap().len() < 2 {
            assert!(
                Instant::now() < wait_deadline2,
                "timed out waiting for pending calls"
            );
            std::thread::sleep(Duration::from_millis(2));
        }

        bridge.fail_all_pending("helper host disconnected");
        let (res3, elapsed3) = t3.join().unwrap();
        let (res4, elapsed4) = t4.join().unwrap();
        assert_eq!(res3.unwrap_err(), "helper host disconnected");
        assert_eq!(res4.unwrap_err(), "helper host disconnected");
        assert!(elapsed3 < Duration::from_secs(2));
        assert!(elapsed4 < Duration::from_secs(2));
        assert!(bridge.pending.lock().unwrap().is_empty());
    }

    #[test]
    fn live_cdp_resolve_locator_scopes_multi_segment_chains_and_filters_non_descendants() {
        let dom_nodes = json!({
            "url": "https://example.test/shop",
            "title": "Shop",
            "nodes": [
                {
                    "node_id": "n1",
                    "role": "dialog",
                    "name": "Confirm Delete",
                    "tag": "div",
                    "text": "Confirm Delete",
                    "attached": true,
                    "bbox": { "x": 10.0, "y": 10.0, "width": 300.0, "height": 200.0 }
                },
                {
                    "node_id": "n2",
                    "role": "button",
                    "name": "Confirm",
                    "tag": "button",
                    "text": "Confirm",
                    "attached": true,
                    "bbox": { "x": 20.0, "y": 140.0, "width": 90.0, "height": 32.0 }
                },
                {
                    "node_id": "n3",
                    "role": "button",
                    "name": "Cancel",
                    "tag": "button",
                    "text": "Cancel",
                    "attached": true,
                    "bbox": { "x": 120.0, "y": 140.0, "width": 90.0, "height": 32.0 }
                },
                {
                    "node_id": "n4",
                    "role": "button",
                    "name": "Confirm",
                    "tag": "button",
                    "text": "Confirm",
                    "attached": true,
                    "bbox": { "x": 400.0, "y": 20.0, "width": 90.0, "height": 32.0 }
                },
                {
                    "node_id": "n5",
                    "role": "button",
                    "name": "Buy",
                    "tag": "button",
                    "text": "Buy",
                    "attached": true,
                    "bbox": { "x": 20.0, "y": 300.0, "width": 80.0, "height": 30.0 }
                },
                {
                    "node_id": "n6",
                    "role": "button",
                    "name": "Buy",
                    "tag": "button",
                    "text": "Buy",
                    "attached": true,
                    "bbox": { "x": 120.0, "y": 300.0, "width": 80.0, "height": 30.0 }
                },
                {
                    "node_id": "n7",
                    "role": "button",
                    "name": "Buy",
                    "tag": "button",
                    "text": "Buy",
                    "attached": true,
                    "bbox": { "x": 500.0, "y": 300.0, "width": 80.0, "height": 30.0 }
                }
            ]
        });

        let card_css_nodes = json!({
            "url": "https://example.test/shop",
            "title": "Shop",
            "nodes": [
                {
                    "node_id": "css0_1",
                    "role": "div",
                    "name": "Product Card",
                    "tag": "div",
                    "text": "Product Card Buy",
                    "attached": true,
                    "bbox": { "x": 10.0, "y": 260.0, "width": 260.0, "height": 120.0 }
                }
            ]
        });

        let bridge = Arc::new(LiveCdpBridge::new());
        let host = MockCdpHost::new(Arc::clone(&bridge), move |view_id, _, method, params| {
            assert_eq!(method, "Runtime.evaluate");
            let expr = params
                .get("expression")
                .and_then(Value::as_str)
                .unwrap_or("");
            let value = if expr.starts_with(LIVE_DOM_PROBE_JS) && !expr.contains("\"mode\":\"css\"")
            {
                Value::String(dom_nodes.to_string())
            } else if expr.contains("queryAllDeep") && expr.contains("\".card\"") {
                Value::String(card_css_nodes.to_string())
            } else if expr.contains("const anc = nodes?.get(a)?.deref();") {
                // Ancestor/descendant edges: n1 -> {n2, n3}; css0_1 -> {n5, n6}.
                // n4 and n7 are top-level non-descendants.
                let is_desc = expr.ends_with(r#"("n1", "n2")"#)
                    || expr.ends_with(r#"("n1", "n3")"#)
                    || expr.ends_with(r#"("css0_1", "n5")"#)
                    || expr.ends_with(r#"("css0_1", "n6")"#);
                Value::Bool(is_desc)
            } else {
                panic!("unexpected Runtime.evaluate expression in test: {expr}");
            };
            Some(CdpCallReply {
                view_id,
                ok: true,
                result: json!({ "result": { "value": value } }),
                error: None,
            })
        });

        let mut backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());

        // 1. `role=dialog >> role=button[name="Confirm"]` scopes to n2 and excludes outside n4.
        let dlg_confirm = Locator::parse(r#"role=dialog >> role=button[name="Confirm"]"#).unwrap();
        let matched = backend.resolve_locator("tab_1", &dlg_confirm).unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].node_id, "n2");

        // 2. `css=.card >> role=button[name="Buy"] >> nth=0` excludes outside n7 BEFORE nth=0.
        let card_buy_0 =
            Locator::parse(r#"css=.card >> role=button[name="Buy"] >> nth=0"#).unwrap();
        let matched_0 = backend.resolve_locator("tab_1", &card_buy_0).unwrap();
        assert_eq!(matched_0.len(), 1);
        assert_eq!(matched_0[0].node_id, "n5");

        let card_buy_1 =
            Locator::parse(r#"css=.card >> role=button[name="Buy"] >> nth=1"#).unwrap();
        let matched_1 = backend.resolve_locator("tab_1", &card_buy_1).unwrap();
        assert_eq!(matched_1.len(), 1);
        assert_eq!(matched_1[0].node_id, "n6");

        // 3. Unmatched parent short-circuits cleanly to empty results.
        let missing_parent =
            Locator::parse(r#"role=dialog[name="No Such Dialog"] >> role=button[name="Confirm"]"#)
                .unwrap();
        let matched_empty = backend.resolve_locator("tab_1", &missing_parent).unwrap();
        assert!(matched_empty.is_empty());
    }

    #[test]
    fn page_wait_redacts_sensitive_urls_on_timeout_and_supports_origin_predicates() {
        let secret_url = "https://alice:hunter2@auth.idp.example/oauth2/login?code=SECRET_999&redirect_uri=https://console.example/cb&state=STATE_XYZ#access_token=TOK_123";
        let make_backend = || {
            let mut backend = omasium_automation::FakePageBackend::new();
            let page = omasium_automation::FakePage::new("tab_1", secret_url, "IdP Sign-in");
            backend.insert_page(page, true);
            backend
        };

        let ext = CallerIdentity::ExternalClient {
            session_id: "sess-1".into(),
            client_id: "cli-agent".into(),
        };
        let target = LiveTabTarget {
            tab_id: "tab_1".into(),
            view_id: 1,
            url: secret_url.into(),
            title: "IdP Sign-in".into(),
            document_revision: 1,
            is_private: false,
            profile_name: "Main".into(),
        };

        // 1. URL timeout redacts userinfo, query params, and fragment.
        let mut wait_url = ActionRequest::new("w1", ActionId::new("page.wait"));
        wait_url.args = json!({
            "url": "https://console.example/server?token=NO_ECHO",
            "timeout_ms": 100
        });
        let resp = execute_automation_request(&ext, &wait_url, &target, make_backend(), None);
        assert_eq!(resp.status, ActionStatus::Timeout);
        let msg = &resp.error.as_ref().unwrap().message;
        assert!(
            msg.contains("https://auth.idp.example/oauth2/login"),
            "{msg}"
        );
        for (idx, marker) in [
            "alice",
            "hunter2",
            "SECRET_999",
            "redirect_uri",
            "STATE_XYZ",
            "TOK_123",
            "NO_ECHO",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                !msg.contains(marker),
                "page.wait timeout leaked disallowed test marker #{idx}"
            );
        }

        // 2. page.origin returns only redacted origin.
        let orig_req = ActionRequest::new("o1", ActionId::new("page.origin"));
        let orig_resp = execute_automation_request(&ext, &orig_req, &target, make_backend(), None);
        assert_eq!(orig_resp.status, ActionStatus::Ok);
        assert_eq!(
            orig_resp.result.as_ref().unwrap()["origin"],
            json!("https://auth.idp.example")
        );

        // 3. origin_not timeout leaks ONLY scheme://host.
        let mut orig_wait = ActionRequest::new("w2", ActionId::new("page.wait"));
        orig_wait.args = json!({
            "origin_not": "https://auth.idp.example",
            "timeout_ms": 100
        });
        let orig_timeout =
            execute_automation_request(&ext, &orig_wait, &target, make_backend(), None);
        assert_eq!(orig_timeout.status, ActionStatus::Timeout);
        let omsg = &orig_timeout.error.as_ref().unwrap().message;
        assert!(omsg.contains("https://auth.idp.example"), "{omsg}");
        assert!(!omsg.contains("/oauth2/login"), "{omsg}");
        assert!(!omsg.contains("SECRET_999"), "{omsg}");
    }

    #[test]
    fn page_read_text_masks_inline_secrets_and_paginates_structured_spa_output() {
        let mock_payload = json!({
            "url": "https://user:pass@console.example/server/ns123?token=SECRET_Q#frag",
            "title": "Dedicated Server Mock",
            "scope": "document",
            "root_count": 1,
            "text": "# Hardware\nProcessor: EPYC 4464P\nAuthorization: Bearer SUPER_SECRET_BEARER\n-----BEGIN PRIVATE KEY-----\nMIIEvAIBADANBgkqhkiG9w0\n-----END PRIVATE KEY-----\n[dialog: Hardware Test]\nSMART test running: 65%\n[/dialog]\n[password] Root password = [REDACTED]",
            "dialogs": [{ "title": "Hardware Test", "text": "SMART test running: 65%\napi_key=LEAKED_KEY" }],
            "definition_lists": [[{ "term": "Processor", "value": "EPYC 4464P" }, { "term": "RAM", "value": "64 GB ECC" }]],
            "tables": [{ "headers": ["Interface", "Bandwidth"], "rows": [["eth0", "1 Gbps"]] }],
            "controls": [{
                "node_id": "n1",
                "tag": "select",
                "role": "combobox",
                "name": "Storage layout",
                "value": "2 x 960 GB NVMe",
                "sensitive": false,
                "disabled": false,
                "selected_label": "2 x 960 GB NVMe",
                "options": [
                    { "label": "2 x 480 GB SSD", "selected": false, "disabled": false },
                    { "label": "2 x 960 GB NVMe", "selected": true, "disabled": false }
                ]
            }],
            "redacted_count": 1,
            "redacted_categories": ["sensitive_input"],
            "truncated_by_nodes": false,
            "error": null
        });

        let bridge = Arc::new(LiveCdpBridge::new());
        let host = MockCdpHost::new(Arc::clone(&bridge), move |view_id, _, method, params| {
            assert_eq!(method, "Runtime.evaluate");
            let expr = params
                .get("expression")
                .and_then(Value::as_str)
                .unwrap_or("");
            assert!(expr.contains("omasium.liveDom.v1"));
            Some(CdpCallReply {
                view_id,
                ok: true,
                result: json!({ "result": { "value": mock_payload.to_string() } }),
                error: None,
            })
        });

        let backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());
        let ext = CallerIdentity::ExternalClient {
            session_id: "sess-1".into(),
            client_id: "mbp-agent".into(),
        };
        let mut req = ActionRequest::new("rt1", ActionId::new("page.read_text"));
        req.args = json!({ "scope": "document", "offset": 0, "max_chars": 512 });

        let resp = execute_automation_request(&ext, &req, &sample_target(), backend, None);
        assert_eq!(resp.status, ActionStatus::Ok);
        let res = resp.result.as_ref().unwrap();
        let serialized = res.to_string();
        assert_eq!(res["url"], json!("https://console.example/server/ns123"));
        assert_eq!(res["origin"], json!("https://console.example"));
        assert!(serialized.contains("EPYC 4464P"));
        assert!(serialized.contains("SMART test running: 65%"));
        assert!(serialized.contains("2 x 960 GB NVMe"));
        assert!(res["redacted_count"].as_u64().unwrap() >= 3);
        for (idx, marker) in [
            "SUPER_SECRET_BEARER",
            "MIIEvAIBADANBgkqhkiG9w0",
            "LEAKED_KEY",
            "SECRET_Q",
            "user:pass",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                !serialized.contains(marker),
                "page.read_text leaked disallowed test marker #{idx}"
            );
        }
    }

    #[test]
    fn page_select_option_selects_native_select_by_exact_label_with_readback() {
        let probe_nodes = json!({
            "url": "https://console.example/install",
            "title": "OS Installer",
            "total": 1,
            "nodes": [{
                "ref_id": "@e1",
                "node_id": "n_sel",
                "role": "combobox",
                "name": "Storage layout",
                "tag": "select",
                "text": "",
                "value": "opaque_id_1",
                "attached": true,
                "disabled": false,
                "in_shadow_dom": true,
                "selected_count": 1,
                "selected_items": ["2 x 480 GB SSD"],
                "options": ["2 x 480 GB SSD", "2 x 960 GB NVMe (RAID 1)"],
                "bbox": { "x": 20.0, "y": 40.0, "width": 260.0, "height": 34.0 }
            }]
        });
        let select_reply = json!({
            "ok": true,
            "kind": "native_select",
            "node_id": "n_sel",
            "selected_label": "2 x 960 GB NVMe (RAID 1)",
            "selected_value": "opaque_id_2",
            "selected_index": 1,
            "selected_labels": ["2 x 960 GB NVMe (RAID 1)"],
            "option_count": 2,
            "available_options": [
                { "label": "2 x 480 GB SSD", "selected": false, "disabled": false },
                { "label": "2 x 960 GB NVMe (RAID 1)", "selected": true, "disabled": false }
            ]
        });

        let bridge = Arc::new(LiveCdpBridge::new());
        let host = MockCdpHost::new(Arc::clone(&bridge), move |view_id, _, method, params| {
            assert_eq!(method, "Runtime.evaluate");
            let expr = params
                .get("expression")
                .and_then(Value::as_str)
                .unwrap_or("");
            let val = if expr.starts_with(LIVE_DOM_PROBE_JS) {
                Value::String(probe_nodes.to_string())
            } else if expr.contains("findInnerSelect") {
                assert!(expr.contains("2 x 960 GB NVMe (RAID 1)"));
                Value::String(select_reply.to_string())
            } else {
                panic!("unexpected CDP expression: {expr}");
            };
            Some(CdpCallReply {
                view_id,
                ok: true,
                result: json!({ "result": { "value": val } }),
                error: None,
            })
        });

        let backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());
        let ext = CallerIdentity::ExternalClient {
            session_id: "sess-1".into(),
            client_id: "mbp-agent".into(),
        };
        let mut req = ActionRequest::new("sel1", ActionId::new("page.select_option"));
        req.args = json!({
            "role": "combobox",
            "name": "Storage layout",
            "label": "2 x 960 GB NVMe (RAID 1)"
        });
        let resp = execute_automation_request(&ext, &req, &sample_target(), backend, None);
        assert_eq!(resp.status, ActionStatus::Ok, "{resp:?}");
        let res = resp.result.as_ref().unwrap();
        assert_eq!(res["selected"], json!(true));
        assert_eq!(res["kind"], json!("native_select"));
        assert_eq!(res["selected_label"], json!("2 x 960 GB NVMe (RAID 1)"));
        assert_eq!(res["selected_index"], json!(1));
    }

    #[test]
    fn canvas_view_and_single_file_picker_enforce_in_memory_bounds_and_zero_path_leakage() {
        // Minimal valid 2x2 PNG bytes (IHDR 2x2) encoded as base64.
        let png_bytes: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x02, 0x00, 0x00,
            0x00, 0xFD, 0xD4, 0x9A, 0x73,
        ];
        let png_b64 = base64_encode_test(&png_bytes);

        // 1. Canvas view probe + in-memory capture strictly sets captureBeyondViewport=false
        //    and returns zero disk output.
        let bridge = Arc::new(LiveCdpBridge::new());
        let png_b64_clone = png_b64.clone();
        let host = MockCdpHost::new(Arc::clone(&bridge), move |view_id, _, method, params| {
            if method == "Runtime.evaluate" {
                let expr = params["expression"].as_str().unwrap_or("");
                let val = if expr.contains("clip_width") {
                    Value::String(
                        json!({
                            "ok": true,
                            "canvas_node_id": "n_kvm",
                            "clip_x": 16,
                            "clip_y": 48,
                            "clip_width": 800,
                            "clip_height": 600,
                            "time_origin": 4242.5
                        })
                        .to_string(),
                    )
                } else {
                    json!(4242.5)
                };
                Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({ "result": { "value": val } }),
                    error: None,
                })
            } else if method == "Page.captureScreenshot" {
                assert_eq!(params["captureBeyondViewport"], json!(false));
                assert_eq!(params["clip"]["width"], json!(800));
                assert_eq!(params["clip"]["height"], json!(600));
                Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({ "data": png_b64_clone }),
                    error: None,
                })
            } else {
                panic!("unexpected CDP method: {method}");
            }
        });

        let probe = probe_canvas_region(&bridge, &host, 1, None, Some("canvas.kvm"), 1280, 800)
            .expect("canvas probe");
        assert_eq!(probe.canvas_node_id, "n_kvm");
        let frame = capture_canvas_in_memory(&bridge, &host, 1, &probe, "png")
            .expect("in-memory canvas capture");
        assert_eq!(frame["disk_output"], json!(false));
        assert_eq!(frame["recorded"], json!(false));
        assert_eq!(frame["grant_consumed"], json!(true));
        assert_eq!(frame["width"], json!(2));
        assert_eq!(frame["height"], json!(2));
        assert_eq!(frame["data_base64"], json!(png_b64));

        // 2. Arbitrary path parameters on page.canvas_view and page.choose_file are denied.
        let ext = CallerIdentity::ExternalClient {
            session_id: "s1".into(),
            client_id: "mbp-agent".into(),
        };
        let mut bad_canvas = ActionRequest::new("c1", ActionId::new("page.canvas_view"));
        bad_canvas.args = json!({ "path": "/tmp/forbidden.png" });
        let bad_canvas_resp = execute_automation_request(
            &ext,
            &bad_canvas,
            &sample_target(),
            omasium_automation::FakePageBackend::new(),
            None,
        );
        assert_eq!(bad_canvas_resp.status, ActionStatus::Denied);
        assert_eq!(
            bad_canvas_resp.error.as_ref().map(|e| e.code.as_str()),
            Some("disk_output_forbidden")
        );

        let mut bad_file = ActionRequest::new("f1", ActionId::new("page.choose_file"));
        bad_file.args = json!({ "path": "/etc/passwd" });
        let bad_file_resp = execute_automation_request(
            &ext,
            &bad_file,
            &sample_target(),
            omasium_automation::FakePageBackend::new(),
            None,
        );
        assert_eq!(bad_file_resp.status, ActionStatus::Denied);
        assert_eq!(
            bad_file_resp.error.as_ref().map(|e| e.code.as_str()),
            Some("arbitrary_file_access_forbidden")
        );

        // 3. Regular file validation rejects directories and accepts a real mock ISO file,
        //    and attach_single_file_via_cdp sends DOM.setFileInputFiles without leaking host path.
        let tmp = tempfile::tempdir().unwrap();
        assert!(validate_regular_file_choice(tmp.path()).is_err());
        let iso_path = tmp.path().join("mock-installer.iso");
        std::fs::write(&iso_path, vec![0xABu8; 4096]).unwrap();
        let validated = validate_regular_file_choice(&iso_path).expect("valid regular file");
        assert_eq!(validated.file_name, "mock-installer.iso");
        assert_eq!(validated.size_bytes, 4096);

        let expected_path = validated.canonical_path.to_str().unwrap().to_owned();
        let fbridge = Arc::new(LiveCdpBridge::new());
        let fhost = MockCdpHost::new(Arc::clone(&fbridge), move |view_id, _, method, params| {
            if method == "Runtime.evaluate" {
                if params["returnByValue"] == json!(false) {
                    Some(CdpCallReply {
                        view_id,
                        ok: true,
                        result: json!({ "result": { "objectId": "obj-iso-input" } }),
                        error: None,
                    })
                } else {
                    Some(CdpCallReply {
                        view_id,
                        ok: true,
                        result: json!({
                            "result": {
                                "value": json!({
                                    "ok": true,
                                    "name": "mock-installer.iso",
                                    "size": 4096
                                }).to_string()
                            }
                        }),
                        error: None,
                    })
                }
            } else if method == "DOM.setFileInputFiles" {
                assert_eq!(params["objectId"], json!("obj-iso-input"));
                assert_eq!(params["files"], json!([expected_path]));
                Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({}),
                    error: None,
                })
            } else {
                panic!("unexpected CDP method: {method}");
            }
        });

        let attached = attach_single_file_via_cdp(&fbridge, &fhost, 1, "n_iso", &validated)
            .expect("attach single file");
        assert_eq!(attached["attached"], json!(true));
        assert_eq!(attached["file_name"], json!("mock-installer.iso"));
        assert_eq!(attached["size_bytes"], json!(4096));
        assert_eq!(attached["grant_consumed"], json!(true));
        assert!(
            !attached.to_string().contains(tmp.path().to_str().unwrap()),
            "host directory path must never leak into external response: {attached}"
        );
    }

    #[test]
    fn live_read_text_and_select_option_js_syntax_and_mock_dom_contract() {
        let node = std::process::Command::new("node").arg("--version").output();
        let Ok(out) = node else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let harness = format!(
            r#"
const readTextFn = {LIVE_READ_TEXT_JS};
const controlStateFn = {CONTROL_STATE_JS};
const selectOptionFn = {LIVE_SELECT_OPTION_JS};
if (typeof readTextFn !== 'function' || typeof controlStateFn !== 'function' || typeof selectOptionFn !== 'function') {{
  throw new Error('scripts did not evaluate to functions');
}}

// Minimal synthetic DOM + open Shadow DOM harness (no external deps).
globalThis.performance = {{ timeOrigin: 1000 }};
globalThis.location = {{ href: 'https://console.example/server/ns1?token=SECRET' }};
globalThis.Event = class Event {{ constructor(type, opts) {{ this.type = type; this.bubbles = !!opts?.bubbles; this.composed = !!opts?.composed; }} }};
globalThis.getComputedStyle = el => ({{ display: el._display || 'block', visibility: 'visible', opacity: '1' }});

class TextNode {{
  constructor(text) {{ this.nodeType = 3; this.textContent = text; }}
}}
class Elem {{
  constructor(tag, attrs = {{}}, children = []) {{
    this.nodeType = 1;
    this.tagName = tag.toUpperCase();
    this.localName = tag.toLowerCase();
    this._attrs = Object.assign({{}}, attrs);
    this.childNodes = [];
    this.children = [];
    this.isConnected = true;
    this.hidden = false;
    this.disabled = !!attrs.disabled;
    this.open = !!attrs.open;
    this.id = attrs.id || '';
    this.value = attrs.value || '';
    this.shadowRoot = null;
    this.parentElement = null;
    this._root = null;
    this._events = [];
    for (const c of children) this.appendChild(c);
  }}
  appendChild(c) {{
    if (typeof c === 'string') c = new TextNode(c);
    this.childNodes.push(c);
    if (c.nodeType === 1) {{
      c.parentElement = this;
      this.children.push(c);
    }}
    return c;
  }}
  getAttribute(k) {{ return k in this._attrs ? String(this._attrs[k]) : null; }}
  hasAttribute(k) {{ return k in this._attrs; }}
  getRootNode() {{ return this._root || globalThis.document; }}
  closest(sel) {{
    let p = this;
    while (p) {{ if (p.matches(sel)) return p; p = p.parentElement; }}
    return null;
  }}
  matches(sel) {{
    return sel.split(',').some(part => {{
      const s = part.trim();
      if (s === ':disabled') return this.disabled;
      if (s === 'select') return this.localName === 'select';
      if (s === 'select[multiple]') return this.localName === 'select' && !!this.multiple;
      if (s === 'option') return this.localName === 'option';
      if (s === '[role="combobox"]') return this.getAttribute('role') === 'combobox';
      if (s === 'input[list]') return this.localName === 'input' && this.hasAttribute('list');
      if (s === 'input[type="checkbox"]') return this.localName === 'input' && this.getAttribute('type') === 'checkbox';
      if (s === 'input[type="radio"]') return this.localName === 'input' && this.getAttribute('type') === 'radio';
      if (s === '[aria-hidden="true"]') return this.getAttribute('aria-hidden') === 'true';
      if (s === '[inert]') return this.hasAttribute('inert');
      if (s === '[aria-disabled="true"]') return this.getAttribute('aria-disabled') === 'true';
      if (s === 'dialog[open]') return this.localName === 'dialog' && this.open;
      if (s === '[role="dialog"]') return this.getAttribute('role') === 'dialog';
      if (s === '[role="alertdialog"]') return this.getAttribute('role') === 'alertdialog';
      if (s === '[aria-modal="true"]') return this.getAttribute('aria-modal') === 'true';
      if (s === 'main') return this.localName === 'main';
      if (s === '[role="main"]') return this.getAttribute('role') === 'main';
      if (s === 'input,textarea,select') return ['input','textarea','select'].includes(this.localName);
      if (s === 'input:not([type="hidden"]),textarea') return (this.localName === 'input' && this.getAttribute('type') !== 'hidden') || this.localName === 'textarea';
      return s === this.localName;
    }});
  }}
  checkVisibility() {{ return true; }}
  getBoundingClientRect() {{ return {{ x: 10, y: 10, width: 200, height: 30 }}; }}
  getClientRects() {{ return [{{ width: 200, height: 30 }}]; }}
  focus() {{}}
  dispatchEvent(ev) {{ this._events.push(ev.type); return true; }}
  get textContent() {{ return this.childNodes.map(c => c.textContent).join(''); }}
  get innerText() {{ return this.textContent; }}
  querySelectorAll(sel) {{
    const out = [];
    const walk = n => {{
      for (const ch of n.children || []) {{
        if (ch.matches(sel)) out.push(ch);
        walk(ch);
      }}
    }};
    walk(this);
    return out;
  }}
  contains(other) {{
    if (this === other) return true;
    return this.children.some(c => c.contains(other));
  }}
}}

// Build synthetic dedicated-server SPA with open Shadow DOM, <dl>, <table>, <dialog open>,
// sensitive inputs, and a shadow-wrapped native <select> with opaque values.
const body = new Elem('body');
const main = new Elem('main');
const cardHost = new Elem('ods-hardware-card');
const sr = {{
  children: [], childNodes: [],
  querySelectorAll(sel) {{ return new Elem('div', {{}}, this.children).querySelectorAll(sel); }}
}};
const dl = new Elem('dl', {{}}, [
  new Elem('dt', {{}}, ['Processor']),
  new Elem('dd', {{}}, ['EPYC 4464P 12c']),
  new Elem('dt', {{}}, ['RAM']),
  new Elem('dd', {{}}, ['64 GB DDR5 ECC']),
]);
const tbl = new Elem('table', {{}}, [
  new Elem('tr', {{}}, [new Elem('th', {{}}, ['Link']), new Elem('th', {{}}, ['Bandwidth'])]),
  new Elem('tr', {{}}, [new Elem('td', {{}}, ['eth0']), new Elem('td', {{}}, ['1 Gbps'])]),
]);
const pw = new Elem('input', {{ type: 'password', name: 'root_pw', value: 'TOP_SECRET_PW' }});
const tok = new Elem('input', {{ type: 'text', name: 'api_token', value: 'SECRET_API_TOKEN_99' }});

// Native <select> inside open Shadow DOM with opaque option values.
const opt1 = new Elem('option', {{ value: 'opaque_ssd_480' }}, ['2 x 480 GB SSD']);
opt1.label = '2 x 480 GB SSD'; opt1.selected = true;
const opt2 = new Elem('option', {{ value: 'opaque_nvme_960' }}, ['2 x 960 GB NVMe (RAID 1)']);
opt2.label = '2 x 960 GB NVMe (RAID 1)'; opt2.selected = false;
const opt3 = new Elem('option', {{ value: 'opaque_disabled', disabled: true }}, ['Legacy HDD']);
opt3.label = 'Legacy HDD'; opt3.selected = false;
const sel = new Elem('select', {{ 'aria-label': 'Storage layout' }}, [opt1, opt2, opt3]);
sel.options = [opt1, opt2, opt3];
Object.defineProperty(sel, 'selectedIndex', {{
  get() {{ return sel.options.findIndex(o => o.selected); }},
  set(i) {{ sel.options.forEach((o, idx) => {{ o.selected = idx === i; }}); }}
}});
Object.defineProperty(sel, 'selectedOptions', {{
  get() {{ return sel.options.filter(o => o.selected); }}
}});
sel._root = sr;
sr.children = [dl, tbl, pw, tok, sel];
sr.childNodes = sr.children;
cardHost.shadowRoot = sr;
main.appendChild(cardHost);

const dlg = new Elem('dialog', {{ open: true, role: 'dialog', 'aria-modal': 'true', 'aria-label': 'Hardware Test' }}, [
  new Elem('p', {{}}, ['SMART test running: 42% complete — NVMe0 healthy.'])
]);
body.appendChild(main);
body.appendChild(dlg);

globalThis.document = {{
  title: 'Dedicated Server Mock',
  body,
  documentElement: body,
  children: [body],
  querySelectorAll: s => body.querySelectorAll(s),
  getElementById: () => null,
}};

// 1. Verify live_read_text.js extracts shadow DOM <dl>, <table>, <dialog open>, <select> options,
//    and strictly masks password + api_token inputs.
const readOut = JSON.parse(readTextFn({{ scope: 'document' }}, controlStateFn));
if (readOut.error) throw new Error('readText error: ' + readOut.error);
if (!readOut.text.includes('EPYC 4464P 12c')) throw new Error('missing shadow dl value: ' + readOut.text);
if (!readOut.text.includes('1 Gbps')) throw new Error('missing shadow table value: ' + readOut.text);
if (!readOut.text.includes('SMART test running: 42% complete')) throw new Error('missing dialog body: ' + readOut.text);
if (readOut.text.includes('TOP_SECRET_PW') || readOut.text.includes('SECRET_API_TOKEN_99')) {{
  throw new Error('leaked sensitive input value in readText: ' + readOut.text);
}}
if (readOut.redacted_count < 2) throw new Error('expected >= 2 redacted controls');

// 2. Verify control_state.js surfaces selected_items & options for single-select <select>.
const cs = controlStateFn(sel, true);
if (!cs.selected_items || cs.selected_items[0] !== '2 x 480 GB SSD') {{
  throw new Error('controlState missing selected label: ' + JSON.stringify(cs));
}}
if (!cs.options || !cs.options.includes('2 x 960 GB NVMe (RAID 1)')) {{
  throw new Error('controlState missing sanitized options: ' + JSON.stringify(cs));
}}

// 3. Verify live_select_option.js selects inner shadow <select> by exact label & reads back.
const selCtrl = readOut.controls.find(c => c.tag === 'select');
const selectOk = JSON.parse(selectOptionFn({{ nodeId: selCtrl.node_id, label: '2 x 960 GB NVMe (RAID 1)' }}));
if (!selectOk.ok || selectOk.selected_label !== '2 x 960 GB NVMe (RAID 1)' || selectOk.selected_index !== 1) {{
  throw new Error('selectOption failed: ' + JSON.stringify(selectOk));
}}
if (!sel._events.includes('input') || !sel._events.includes('change')) {{
  throw new Error('selectOption did not dispatch input+change: ' + JSON.stringify(sel._events));
}}
const selectDisabled = JSON.parse(selectOptionFn({{ nodeId: selCtrl.node_id, label: 'Legacy HDD' }}));
if (selectDisabled.ok || selectDisabled.code !== 'option_disabled') {{
  throw new Error('expected option_disabled: ' + JSON.stringify(selectDisabled));
}}
console.log('JS_MOCK_DOM_OK');
"#
        );
        let run = std::process::Command::new("node")
            .arg("-e")
            .arg(&harness)
            .output()
            .expect("run node mock DOM contract test");
        assert!(
            run.status.success(),
            "Node JS mock DOM contract test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(String::from_utf8_lossy(&run.stdout).contains("JS_MOCK_DOM_OK"));
    }

    #[test]
    fn hidden_document_click_uses_trusted_dom_fallback_immediately() {
        let probe_nodes = json!({
            "url": "https://console.example/servers",
            "title": "Servers",
            "total": 1,
            "nodes": [{
                "ref_id": "@e1",
                "node_id": "n_btn",
                "frame_id": "main",
                "frame_url": "https://console.example/servers",
                "role": "button",
                "name": "Reboot",
                "tag": "button",
                "text": "Reboot",
                "attached": true,
                "disabled": false,
                "bbox": { "x": 40.0, "y": 80.0, "width": 120.0, "height": 34.0 }
            }]
        });

        let bridge = Arc::new(LiveCdpBridge::new());
        let saw_user_gesture = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_mouse_event = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gesture_flag = Arc::clone(&saw_user_gesture);
        let mouse_flag = Arc::clone(&saw_mouse_event);

        let host = MockCdpHost::new(Arc::clone(&bridge), move |view_id, _, method, params| {
            if method == "Input.dispatchMouseEvent" {
                mouse_flag.store(true, Ordering::SeqCst);
                panic!("hidden document click must skip Input.dispatchMouseEvent");
            }
            assert_eq!(method, "Runtime.evaluate");
            let expr = params["expression"].as_str().unwrap_or("");
            let val = if expr.starts_with(LIVE_DOM_PROBE_JS) {
                Value::String(probe_nodes.to_string())
            } else if expr.contains("scrollIntoView") {
                Value::Bool(false)
            } else if expr.contains("elementFromPoint") {
                Value::String("n_btn".into())
            } else if expr == "Boolean(document.hidden)" {
                Value::Bool(true)
            } else if expr.contains("el.click()") {
                if params.get("userGesture").and_then(Value::as_bool) == Some(true) {
                    gesture_flag.store(true, Ordering::SeqCst);
                }
                Value::String(json!({ "ok": true }).to_string())
            } else {
                panic!("unexpected Runtime.evaluate expression: {expr}");
            };
            Some(CdpCallReply {
                view_id,
                ok: true,
                result: json!({ "result": { "value": val } }),
                error: None,
            })
        });

        let backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());
        let ext = CallerIdentity::ExternalClient {
            session_id: "sess-bg".into(),
            client_id: "bg-agent".into(),
        };
        let mut req = ActionRequest::new("c_bg", ActionId::new("page.click"));
        req.args = json!({ "ref": "@e1" });

        let resp = execute_automation_request(&ext, &req, &sample_target(), backend, None);
        assert_eq!(resp.status, ActionStatus::Ok, "{resp:?}");
        let res = resp.result.as_ref().unwrap();
        assert_eq!(res["clicked"], json!(true));
        assert_eq!(res["activation_mode"], json!("dom_fallback"));
        assert!(saw_user_gesture.load(Ordering::SeqCst));
        assert!(!saw_mouse_event.load(Ordering::SeqCst));
    }

    #[test]
    fn pointer_timeout_falls_back_cleanly_but_never_double_clicks_after_mouse_pressed() {
        let target = ActionTarget {
            tab_id: "tab_1".into(),
            frame_id: "main".into(),
            node_id: "n_btn".into(),
            locator_summary: "role=button[name=\"Save\"]".into(),
            point: (100.0, 50.0),
            document_revision: 1,
        };

        // 1. Timeout on `mouseMoved` (hidden Hyprland workspace / Space) triggers DOM fallback.
        let bridge1 = Arc::new(LiveCdpBridge::new());
        let fallback_calls1 = Arc::new(AtomicU64::new(0));
        let fc1 = Arc::clone(&fallback_calls1);
        let host1 = MockCdpHost::new(Arc::clone(&bridge1), move |view_id, _, method, params| {
            if method == "Input.dispatchMouseEvent" {
                return Some(CdpCallReply {
                    view_id,
                    ok: false,
                    result: Value::Null,
                    error: Some(
                        "CDP method 'Input.dispatchMouseEvent' timed out after 1200 ms".into(),
                    ),
                });
            }
            let expr = params["expression"].as_str().unwrap_or("");
            let val = if expr == "Boolean(document.hidden)" {
                Value::Bool(false)
            } else if expr.contains("el.click()") {
                assert_eq!(params.get("userGesture"), Some(&json!(true)));
                fc1.fetch_add(1, Ordering::SeqCst);
                Value::String(json!({ "ok": true }).to_string())
            } else {
                panic!("unexpected eval: {expr}");
            };
            Some(CdpCallReply {
                view_id,
                ok: true,
                result: json!({ "result": { "value": val } }),
                error: None,
            })
        });
        let mut backend1 = LiveCdpPageBackend::with_sender(bridge1, host1, sample_target());
        backend1
            .dispatch_click(&target)
            .expect("fallback click succeeds");
        assert_eq!(backend1.last_click_activation_mode(), "dom_fallback");
        assert_eq!(fallback_calls1.load(Ordering::SeqCst), 1);

        // 2. Timeout on `mouseReleased` AFTER `mousePressed` succeeded must NOT run DOM fallback.
        let bridge2 = Arc::new(LiveCdpBridge::new());
        let fallback_calls2 = Arc::new(AtomicU64::new(0));
        let fc2 = Arc::clone(&fallback_calls2);
        let host2 = MockCdpHost::new(Arc::clone(&bridge2), move |view_id, _, method, params| {
            if method == "Input.dispatchMouseEvent" {
                let kind = params["type"].as_str().unwrap_or("");
                if kind == "mouseReleased" {
                    return Some(CdpCallReply {
                        view_id,
                        ok: false,
                        result: Value::Null,
                        error: Some(
                            "CDP method 'Input.dispatchMouseEvent' timed out after 2000 ms".into(),
                        ),
                    });
                }
                return Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({}),
                    error: None,
                });
            }
            let expr = params["expression"].as_str().unwrap_or("");
            if expr == "Boolean(document.hidden)" {
                return Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({ "result": { "value": false } }),
                    error: None,
                });
            }
            if expr.contains("el.click()") {
                fc2.fetch_add(1, Ordering::SeqCst);
            }
            Some(CdpCallReply {
                view_id,
                ok: true,
                result: json!({ "result": { "value": json!({ "ok": true }).to_string() } }),
                error: None,
            })
        });
        let mut backend2 = LiveCdpPageBackend::with_sender(bridge2, host2, sample_target());
        let err = backend2
            .dispatch_click(&target)
            .expect_err("mouseReleased timeout must fail without double-click");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert_eq!(fallback_calls2.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cross_origin_oopif_discovery_merges_snapshot_read_text_and_blocks_captcha_payment_frames() {
        assert!(is_blocked_third_party_frame_url(
            "https://challenges.cloudflare.com/turnstile/v0/api"
        ));
        assert!(is_blocked_third_party_frame_url(
            "https://js.stripe.com/v3/elements"
        ));
        assert!(is_blocked_third_party_frame_url(
            "https://www.google.com/recaptcha/api2/anchor"
        ));
        assert!(is_blocked_third_party_frame_url(
            "https://www.paypal.com/checkoutnow"
        ));
        assert!(!is_blocked_third_party_frame_url(
            "https://classic.ovh.example/manager/dedicated/"
        ));

        let main_probe = json!({
            "url": "https://www.ovh.example/manager/",
            "title": "OVH Manager Shell",
            "total": 1,
            "nodes": [{
                "ref_id": "@e1",
                "node_id": "n_shell_iframe",
                "frame_id": "main",
                "frame_url": "https://www.ovh.example/manager/",
                "role": "iframe",
                "name": "Classic Dedicated Panel",
                "tag": "iframe",
                "text": "",
                "attached": true,
                "disabled": false,
                "bbox": { "x": 200.0, "y": 60.0, "width": 900.0, "height": 700.0 }
            }],
            "inaccessible_frames": [
                {
                    "tag": "iframe",
                    "name": "dedicated-frame",
                    "title": "Classic Dedicated Panel",
                    "src": "https://classic.ovh.example/manager/dedicated/",
                    "offset_x": 200.0,
                    "offset_y": 60.0,
                    "width": 900.0,
                    "height": 700.0,
                    "depth": 1
                },
                {
                    "tag": "iframe",
                    "name": "cf-turnstile",
                    "title": "Challenge",
                    "src": "https://challenges.cloudflare.com/cdn-cgi/challenge",
                    "offset_x": 10.0,
                    "offset_y": 10.0,
                    "width": 300.0,
                    "height": 65.0,
                    "depth": 1
                }
            ]
        });

        let child_probe = json!({
            "url": "https://classic.ovh.example/manager/dedicated/",
            "title": "Dedicated Server",
            "total": 1,
            "nodes": [{
                "ref_id": "@f1e1",
                "node_id": "n_child_btn",
                "frame_id": "FRAME_OVH",
                "frame_url": "https://classic.ovh.example/manager/dedicated/",
                "role": "button",
                "name": "Install OS",
                "tag": "button",
                "text": "Install OS",
                "attached": true,
                "disabled": false,
                "bbox": { "x": 30.0, "y": 40.0, "width": 140.0, "height": 36.0 }
            }],
            "inaccessible_frames": []
        });

        let main_read_text = json!({
            "url": "https://www.ovh.example/manager/",
            "title": "OVH Manager Shell",
            "scope": "document",
            "root_count": 1,
            "text": "# Manager Shell",
            "dialogs": [],
            "definition_lists": [],
            "tables": [],
            "controls": [],
            "inaccessible_frames": [{
                "tag": "iframe",
                "name": "dedicated-frame",
                "title": "Classic Dedicated Panel",
                "src": "https://classic.ovh.example/manager/dedicated/"
            }],
            "redacted_count": 0,
            "redacted_categories": [],
            "truncated_by_nodes": false,
            "error": null
        });

        let child_read_text = json!({
            "url": "https://classic.ovh.example/manager/dedicated/",
            "title": "Dedicated Server",
            "scope": "document",
            "root_count": 1,
            "text": "Server: ns500.ovh.example\nAuthorization: Bearer FRAME_SECRET_TOKEN",
            "dialogs": [],
            "definition_lists": [],
            "tables": [],
            "controls": [{
                "node_id": "n_child_btn",
                "ref_id": "@f1e1",
                "tag": "button",
                "role": "button",
                "name": "Install OS",
                "value": null,
                "sensitive": false,
                "disabled": false
            }],
            "inaccessible_frames": [],
            "redacted_count": 0,
            "redacted_categories": [],
            "truncated_by_nodes": false,
            "error": null
        });

        let bridge = Arc::new(LiveCdpBridge::new());
        let detached_sessions = Arc::new(Mutex::new(Vec::<String>::new()));
        let attached_targets = Arc::new(Mutex::new(Vec::<String>::new()));
        let detached_c = Arc::clone(&detached_sessions);
        let attached_c = Arc::clone(&attached_targets);

        let host = MockCdpHost::new(Arc::clone(&bridge), move |view_id, _, method, params| {
            match method {
                "Page.getFrameTree" => Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({
                        "frameTree": {
                            "frame": { "id": "MAIN", "url": "https://www.ovh.example/manager/" },
                            "childFrames": [
                                {
                                    "frame": {
                                        "id": "FRAME_OVH",
                                        "url": "https://classic.ovh.example/manager/dedicated/",
                                        "name": "dedicated-frame"
                                    }
                                },
                                {
                                    "frame": {
                                        "id": "FRAME_CF",
                                        "url": "https://challenges.cloudflare.com/cdn-cgi/challenge",
                                        "name": "cf-turnstile"
                                    }
                                },
                                {
                                    "frame": {
                                        "id": "FRAME_STRIPE",
                                        "url": "https://js.stripe.com/v3/card",
                                        "name": "stripe"
                                    }
                                }
                            ]
                        }
                    }),
                    error: None,
                }),
                "Page.createIsolatedWorld" => {
                    // Simulate OOPIF where isolated world on main target fails -> triggers Target.attachToTarget.
                    assert_eq!(params["frameId"], json!("FRAME_OVH"));
                    Some(CdpCallReply {
                        view_id,
                        ok: false,
                        result: Value::Null,
                        error: Some("No frame for given id found".into()),
                    })
                }
                "Target.getTargets" => Some(CdpCallReply {
                    view_id,
                    ok: true,
                    result: json!({
                        "targetInfos": [
                            {
                                "targetId": "FRAME_OVH",
                                "type": "iframe",
                                "url": "https://classic.ovh.example/manager/dedicated/"
                            },
                            {
                                "targetId": "FRAME_CF",
                                "type": "iframe",
                                "url": "https://challenges.cloudflare.com/cdn-cgi/challenge"
                            }
                        ]
                    }),
                    error: None,
                }),
                "Target.attachToTarget" => {
                    let tid = params["targetId"].as_str().unwrap_or("").to_owned();
                    attached_c.lock().unwrap().push(tid.clone());
                    assert_eq!(tid, "FRAME_OVH");
                    assert_eq!(params["flatten"], json!(true));
                    Some(CdpCallReply {
                        view_id,
                        ok: true,
                        result: json!({ "sessionId": "oopif-sess-1" }),
                        error: None,
                    })
                }
                "Target.detachFromTarget" => {
                    if let Some(sid) = params["sessionId"].as_str() {
                        detached_c.lock().unwrap().push(sid.to_owned());
                    }
                    None
                }
                "Runtime.evaluate" => {
                    let expr = params["expression"].as_str().unwrap_or("");
                    let val = if expr.starts_with(LIVE_DOM_PROBE_JS) {
                        if expr.contains("\"refPrefix\":\"f1\"") {
                            Value::String(child_probe.to_string())
                        } else {
                            Value::String(main_probe.to_string())
                        }
                    } else if expr.contains("inaccessible_frames")
                        && expr.contains("readComposedText")
                    {
                        if expr.contains("null")
                            && attached_c.lock().unwrap().len() == 1
                            && !expr.contains("scope\":\"main")
                            && expr.contains("\"ref\":null")
                        {
                            // Distinguish child vs main by whether `attached_targets` was already populated.
                            Value::String(child_read_text.to_string())
                        } else {
                            Value::String(main_read_text.to_string())
                        }
                    } else if expr.contains("scrollIntoView") {
                        Value::Bool(false)
                    } else if expr.contains("elementFromPoint") {
                        // Translated viewport (200 + 30 + 70, 60 + 40 + 18) = (300, 118) -> frame-local (100, 58).
                        assert!(
                            expr.contains("(100, 58)"),
                            "expected frame-local hit_test coords: {expr}"
                        );
                        Value::String("n_child_btn".into())
                    } else if expr == "Boolean(document.hidden)" {
                        Value::Bool(true)
                    } else if expr.contains("el.click()") {
                        assert!(expr.contains("n_child_btn"));
                        Value::String(json!({ "ok": true }).to_string())
                    } else {
                        panic!("unexpected eval: {expr}");
                    };
                    Some(CdpCallReply {
                        view_id,
                        ok: true,
                        result: json!({ "result": { "value": val } }),
                        error: None,
                    })
                }
                other => panic!("unexpected CDP method: {other}"),
            }
        });

        let mut backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());
        let (snap, total) = backend.snapshot_page("tab_1", 0, 50, None).unwrap();
        assert_eq!(total, 2);
        assert_eq!(snap.nodes.len(), 2);
        let child_node = snap
            .nodes
            .iter()
            .find(|n| n.ref_id == "@f1e1")
            .expect("child ref");
        assert_eq!(child_node.frame_id, "FRAME_OVH");
        assert_eq!(child_node.node_id, "f:FRAME_OVH:n_child_btn");
        assert_eq!(child_node.name, "Install OS");

        // Only FRAME_OVH was ever attached; Cloudflare & Stripe frames were strictly blocked.
        assert_eq!(
            *attached_targets.lock().unwrap(),
            vec!["FRAME_OVH".to_owned()]
        );

        // Clicking `@f1e1` resolves inside the OOPIF, translates hit_test coords, and clicks cleanly!
        let locator = Locator::from_ref("@f1e1", None).unwrap();
        let outcome = ActionabilityEngine::click(
            &mut backend,
            "tab_1",
            &locator,
            &ActionOptions::default(),
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(outcome.target.node_id, "f:FRAME_OVH:n_child_btn");
        assert_eq!(outcome.target.point, (300.0, 118.0));
        assert_eq!(backend.last_click_activation_mode(), "dom_fallback");

        // `read_scoped_text` merges child frame text wrapped in `[frame: ...]` and redacts inline secrets.
        let read = backend
            .read_scoped_text("tab_1", &json!({ "scope": "document" }))
            .unwrap();
        let text = read["text"].as_str().unwrap_or("");
        assert!(text.contains("[frame: Classic Dedicated Panel]"), "{text}");
        assert!(text.contains("ns500.ovh.example"), "{text}");
        assert!(
            !text.contains("FRAME_SECRET_TOKEN"),
            "secret leaked from child frame"
        );

        // Dropping backend detaches the flattened OOPIF session cleanly.
        drop(backend);
        assert_eq!(
            *detached_sessions.lock().unwrap(),
            vec!["oopif-sess-1".to_owned()]
        );
    }

    #[test]
    fn node_mock_dom_same_origin_iframe_traversal_for_probe_and_read_text() {
        let probe_js = serde_json::to_string(LIVE_DOM_PROBE_JS).unwrap();
        let read_js = serde_json::to_string(LIVE_READ_TEXT_JS).unwrap();
        let ctrl_js = serde_json::to_string(CONTROL_STATE_JS).unwrap();

        let harness = format!(
            r#"
const probeFn = eval('(' + {probe_js} + ')');
const readFn = eval('(' + {read_js} + ')');
const ctrlFn = eval('(' + {ctrl_js} + ')');

globalThis.performance = {{ timeOrigin: 9999 }};
globalThis.location = {{ href: 'https://console.example/shell' }};
globalThis.CSS = {{ escape: s => String(s) }};
globalThis.Node = {{ TEXT_NODE: 3, ELEMENT_NODE: 1 }};

class TextNode {{
  constructor(text) {{ this.nodeType = 3; this.textContent = text; }}
}}
class Elem {{
  constructor(tag, attrs, kids, rect, ownerDoc) {{
    this.nodeType = 1;
    this.tagName = tag.toUpperCase();
    this.localName = tag.toLowerCase();
    this._attrs = Object.assign({{}}, attrs || {{}});
    this.id = this._attrs.id || '';
    this.value = this._attrs.value;
    this.src = this._attrs.src || '';
    this.type = this._attrs.type || '';
    this.isConnected = true;
    this.hidden = false;
    this.childNodes = [];
    this.children = [];
    this.parentElement = null;
    this._rect = rect || {{ x: 10, y: 10, left: 10, top: 10, width: 140, height: 32 }};
    this.ownerDocument = ownerDoc;
    for (const k of kids || []) {{
      if (typeof k === 'string') this.childNodes.push(new TextNode(k));
      else {{
        k.parentElement = this;
        this.childNodes.push(k);
        this.children.push(k);
      }}
    }}
  }}
  getAttribute(k) {{ return Object.prototype.hasOwnProperty.call(this._attrs, k) ? String(this._attrs[k]) : null; }}
  hasAttribute(k) {{ return Object.prototype.hasOwnProperty.call(this._attrs, k); }}
  get textContent() {{ return this.childNodes.map(c => c.textContent).join(' '); }}
  get innerText() {{ return this.textContent; }}
  getRootNode() {{ return this.ownerDocument; }}
  closest() {{ return null; }}
  checkVisibility() {{ return true; }}
  getClientRects() {{ return [this._rect]; }}
  getBoundingClientRect() {{ return this._rect; }}
  matches(sel) {{
    return sel.split(',').some(p => {{
      p = p.trim();
      if (p === ':disabled') return this.hasAttribute('disabled');
      if (p === 'input[type="password"]') return this.localName === 'input' && this.type === 'password';
      if (p === 'input[type="hidden"]') return this.localName === 'input' && this.type === 'hidden';
      if (p === 'input[type="file"]') return this.localName === 'input' && this.type === 'file';
      if (p === 'input[type="checkbox"]') return this.localName === 'input' && this.type === 'checkbox';
      if (p === 'input[type="radio"]') return this.localName === 'input' && this.type === 'radio';
      if (p.startsWith('[')) return false;
      return this.localName === p;
    }});
  }}
  querySelectorAll(sel) {{
    const out = [];
    const walk = n => {{
      if (n.matches(sel)) out.push(n);
      for (const c of n.children) walk(c);
    }};
    walk(this);
    return out;
  }}
}}

const mainWin = {{
  getComputedStyle: el => ({{
    display: 'block', visibility: 'visible', opacity: '1',
    borderLeftWidth: el.localName === 'iframe' ? '2px' : '0px',
    borderTopWidth: el.localName === 'iframe' ? '3px' : '0px',
    paddingLeft: el.localName === 'iframe' ? '5px' : '0px',
    paddingTop: el.localName === 'iframe' ? '4px' : '0px',
  }})
}};
globalThis.window = mainWin;
globalThis.getComputedStyle = mainWin.getComputedStyle;

const childDoc = {{ URL: 'https://console.example/classic/panel', title: 'Classic Panel', defaultView: mainWin }};
const childBtn = new Elem('button', {{}}, ['Reinstall Node'], {{ x: 15, y: 25, left: 15, top: 25, width: 120, height: 30 }}, childDoc);
const childPw = new Elem('input', {{ type: 'password', name: 'root_password', value: 'CHILD_PW_SECRET' }}, [], {{ x: 15, y: 65, left: 15, top: 65, width: 160, height: 28 }}, childDoc);
const childHeading = new Elem('h2', {{}}, ['Embedded Server Details'], {{ x: 15, y: 5, left: 15, top: 5, width: 200, height: 20 }}, childDoc);
childDoc.body = new Elem('body', {{}}, [childHeading, childBtn, childPw], {{ x: 0, y: 0, left: 0, top: 0, width: 600, height: 400 }}, childDoc);
childDoc.documentElement = childDoc.body;
childDoc.children = [childDoc.body];
childDoc.querySelectorAll = s => childDoc.body.querySelectorAll(s);

const mainDoc = {{ URL: 'https://console.example/shell', title: 'Shell', defaultView: mainWin }};
const sameFrame = new Elem('iframe', {{ name: 'classic', title: 'Classic Panel', src: 'https://console.example/classic/panel' }}, [], {{ x: 100, y: 50, left: 100, top: 50, width: 600, height: 400 }}, mainDoc);
sameFrame.contentDocument = childDoc;

const crossFrame = new Elem('iframe', {{ name: 'remote', title: 'Remote Panel', src: 'https://remote.example/embed' }}, [], {{ x: 100, y: 480, left: 100, top: 480, width: 500, height: 300 }}, mainDoc);
Object.defineProperty(crossFrame, 'contentDocument', {{ get() {{ throw new Error('SecurityError'); }} }});

mainDoc.body = new Elem('body', {{}}, [sameFrame, crossFrame], {{ x: 0, y: 0, left: 0, top: 0, width: 1000, height: 900 }}, mainDoc);
mainDoc.documentElement = mainDoc.body;
mainDoc.children = [mainDoc.body];
mainDoc.querySelectorAll = s => mainDoc.body.querySelectorAll(s);
globalThis.document = mainDoc;

const probed = JSON.parse(probeFn({{ mode: 'snapshot', offset: 0, limit: 50 }}, ctrlFn));
if (probed.error) throw new Error('probe error: ' + probed.error);
const btnNode = probed.nodes.find(n => n.role === 'button' && n.name === 'Reinstall Node');
if (!btnNode) throw new Error('same-origin iframe button missing: ' + JSON.stringify(probed.nodes));
// Expected offset: iframe left(100) + borderLeft(2) + paddingLeft(5) + btn x(15) = 122
// Expected offset: iframe top(50) + borderTop(3) + paddingTop(4) + btn y(25) = 82
if (btnNode.bbox.x !== 122 || btnNode.bbox.y !== 82) {{
  throw new Error('wrong iframe bbox translation: ' + JSON.stringify(btnNode.bbox));
}}
if (btnNode.in_shadow_dom !== false) throw new Error('same-origin iframe node wrongly marked in_shadow_dom');
const pwNode = probed.nodes.find(n => n.tag === 'input');
if (!pwNode || pwNode.value !== null) throw new Error('password inside iframe leaked value');
if (probed.inaccessible_frames.length !== 1 || probed.inaccessible_frames[0].name !== 'remote') {{
  throw new Error('missing inaccessible cross-origin frame hint: ' + JSON.stringify(probed.inaccessible_frames));
}}

const read = JSON.parse(readFn({{ scope: 'document' }}, ctrlFn));
if (read.error) throw new Error('read error: ' + read.error);
if (!read.text.includes('[frame: Classic Panel]') || !read.text.includes('Embedded Server Details')) {{
  throw new Error('same-origin iframe text missing: ' + read.text);
}}
if (read.text.includes('CHILD_PW_SECRET')) throw new Error('password leaked in iframe readText');
if (read.inaccessible_frames.length !== 1) throw new Error('readText missing inaccessible_frames');
console.log('IFRAME_NODE_MOCK_OK');
"#
        );
        let run = std::process::Command::new("node")
            .arg("-e")
            .arg(&harness)
            .output()
            .expect("run node iframe contract test");
        assert!(
            run.status.success(),
            "Node iframe mock DOM test failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        assert!(String::from_utf8_lossy(&run.stdout).contains("IFRAME_NODE_MOCK_OK"));
    }
}
