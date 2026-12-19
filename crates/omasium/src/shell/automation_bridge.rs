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
    normalize_ws, run_lua_workflow, text_matches,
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
pub struct LiveCdpBridge {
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
            next_request_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
        }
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

/// JavaScript probe executed over internal CEF CDP `Runtime.evaluate` to collect
/// visible interactive & landmark elements (piercing open Shadow DOM) and tag each
/// element with a temporary `data-omasium-node` ID so follow-up CDP actions address
/// the exact verified DOM element without coordinate guessing.
const LIVE_DOM_PROBE_JS: &str = r#"(function() {
  const MAX_NODES = 240;
  const out = [];
  let seq = 0;

  function inferRole(el) {
    const explicit = (el.getAttribute('role') || '').trim().toLowerCase();
    if (explicit) return explicit;
    const tag = el.tagName.toLowerCase();
    if (tag === 'a' && el.hasAttribute('href')) return 'link';
    if (tag === 'button') return 'button';
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return 'combobox';
    if (tag === 'img') return 'img';
    if (/^h[1-6]$/.test(tag)) return 'heading';
    if (tag === 'nav') return 'navigation';
    if (tag === 'main') return 'main';
    if (tag === 'article') return 'article';
    if (tag === 'form') return 'form';
    if (tag === 'input') {
      const t = (el.getAttribute('type') || 'text').toLowerCase();
      if (t === 'checkbox') return 'checkbox';
      if (t === 'radio') return 'radio';
      if (t === 'submit' || t === 'button' || t === 'reset') return 'button';
      if (t === 'search') return 'searchbox';
      return 'textbox';
    }
    return tag;
  }

  function inferName(el) {
    const aria = el.getAttribute('aria-label');
    if (aria && aria.trim()) return aria.trim();
    const labelledBy = el.getAttribute('aria-labelledby');
    if (labelledBy) {
      const parts = labelledBy.split(/\s+/).map(id => {
        const target = document.getElementById(id);
        return target ? (target.textContent || '').trim() : '';
      }).filter(Boolean);
      if (parts.length) return parts.join(' ');
    }
    if (el.id) {
      try {
        const lbl = document.querySelector('label[for="' + CSS.escape(el.id) + '"]');
        if (lbl && (lbl.textContent || '').trim()) return lbl.textContent.trim();
      } catch (_) {}
    }
    const parentLabel = el.closest && el.closest('label');
    if (parentLabel && (parentLabel.textContent || '').trim()) {
      return parentLabel.textContent.trim();
    }
    const ph = el.getAttribute('placeholder');
    if (ph && ph.trim()) return ph.trim();
    const alt = el.getAttribute('alt');
    if (alt && alt.trim()) return alt.trim();
    const title = el.getAttribute('title');
    if (title && title.trim()) return title.trim();
    const txt = (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim();
    if (txt) return txt.slice(0, 140);
    return '';
  }

  function isInteresting(el) {
    const tag = el.tagName.toLowerCase();
    if (['a','button','input','textarea','select','summary','h1','h2','h3','h4','h5','h6','nav','main','article','form','label'].includes(tag)) return true;
    if (el.hasAttribute('role') || el.hasAttribute('data-testid') || el.hasAttribute('tabindex') || el.hasAttribute('onclick')) return true;
    return false;
  }

  function walk(root, inShadow, depth) {
    if (!root || out.length >= MAX_NODES) return;
    const kids = root.children || [];
    for (let i = 0; i < kids.length && out.length < MAX_NODES; i++) {
      const el = kids[i];
      if (!el || el.nodeType !== 1) continue;
      const tag = el.tagName.toLowerCase();
      if (tag === 'script' || tag === 'style' || tag === 'noscript' || tag === 'template') continue;

      if (isInteresting(el)) {
        seq += 1;
        const nodeId = 'n' + seq;
        el.setAttribute('data-omasium-node', nodeId);
        const cs = window.getComputedStyle(el);
        const r = el.getBoundingClientRect();
        const role = inferRole(el);
        const name = inferName(el);
        const text = (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 240);
        const val = ('value' in el && typeof el.value === 'string') ? el.value : null;
        const checked = (el.type === 'checkbox' || el.type === 'radio') ? Boolean(el.checked)
          : (el.getAttribute('aria-checked') === 'true' ? true : (el.getAttribute('aria-checked') === 'false' ? false : null));
        out.push({
          node_id: nodeId,
          role,
          name,
          tag,
          text,
          value: val,
          placeholder: el.getAttribute('placeholder') || null,
          test_id: el.getAttribute('data-testid') || null,
          in_shadow_dom: inShadow,
          depth: Math.min(depth, 8),
          attached: el.isConnected,
          disabled: Boolean(el.disabled) || el.getAttribute('aria-disabled') === 'true',
          checked,
          bbox: (r.width > 0 || r.height > 0) ? { x: r.x, y: r.y, width: r.width, height: r.height } : null,
          visibility: {
            display_none: cs.display === 'none',
            visibility_hidden: cs.visibility === 'hidden' || cs.visibility === 'collapse',
            opacity: Number.isFinite(parseFloat(cs.opacity)) ? parseFloat(cs.opacity) : 1.0,
            aria_hidden: el.getAttribute('aria-hidden') === 'true'
          }
        });
      }

      if (el.shadowRoot) {
        walk(el.shadowRoot, true, depth + 1);
      }
      walk(el, inShadow, depth + 1);
    }
  }

  walk(document.body || document.documentElement, false, 0);
  return JSON.stringify({
    url: location.href,
    title: document.title || '',
    nodes: out
  });
})()"#;

/// Parsed raw DOM node entry emitted by [`LIVE_DOM_PROBE_JS`].
#[derive(Clone, Debug, serde::Deserialize)]
struct RawDomNode {
    node_id: String,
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
    #[serde(default)]
    bbox: Option<BoundingBox>,
    #[serde(default)]
    visibility: ComputedVisibility,
}

const fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, serde::Deserialize)]
struct RawDomProbePayload {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    nodes: Vec<RawDomNode>,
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
    last_snapshot: Option<AriaSnapshot>,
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
            last_snapshot: None,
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
        let reply = self
            .bridge
            .call(
                &self.sender,
                self.target.view_id,
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": false,
                    "silent": true,
                }),
                None,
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

    fn probe_dom(&self) -> Result<RawDomProbePayload, AutomationError> {
        let val = self.cdp_eval_value(LIVE_DOM_PROBE_JS)?;
        let raw = val
            .as_str()
            .ok_or_else(|| AutomationError::Io("DOM probe did not return JSON string".into()))?;
        serde_json::from_str::<RawDomProbePayload>(raw)
            .map_err(|e| AutomationError::Io(format!("DOM probe JSON parse failed: {e}")))
    }

    fn probe_css_selector(
        &self,
        selector: &str,
        id_prefix: &str,
    ) -> Result<Vec<ElementProbe>, AutomationError> {
        let sel_json = serde_json::to_string(selector)
            .map_err(|e| AutomationError::InvalidLocator(e.to_string()))?;
        let prefix_json = serde_json::to_string(id_prefix)
            .map_err(|e| AutomationError::InvalidLocator(e.to_string()))?;
        let js = format!(
            r#"(function(sel, prefix) {{
              function queryAllDeep(root, sel, inShadow, out) {{
                try {{
                  const matched = root.querySelectorAll(sel);
                  for (const el of matched) out.push([el, inShadow]);
                }} catch (e) {{
                  throw new Error('invalid CSS selector: ' + e.message);
                }}
                const all = root.querySelectorAll('*');
                for (const el of all) {{
                  if (el.shadowRoot) queryAllDeep(el.shadowRoot, sel, true, out);
                }}
              }}
              const found = [];
              queryAllDeep(document, sel, false, found);
              const out = [];
              let seq = 0;
              for (const [el, inShadow] of found.slice(0, 64)) {{
                seq += 1;
                let nodeId = el.getAttribute('data-omasium-node');
                if (!nodeId) {{
                  nodeId = prefix + seq;
                  el.setAttribute('data-omasium-node', nodeId);
                }}
                const cs = window.getComputedStyle(el);
                const r = el.getBoundingClientRect();
                out.push({{
                  node_id: nodeId,
                  role: (el.getAttribute('role') || el.tagName).toLowerCase(),
                  name: (el.getAttribute('aria-label') || el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 140),
                  tag: el.tagName.toLowerCase(),
                  text: (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 240),
                  value: ('value' in el && typeof el.value === 'string') ? el.value : null,
                  placeholder: el.getAttribute('placeholder') || null,
                  test_id: el.getAttribute('data-testid') || null,
                  in_shadow_dom: inShadow,
                  depth: 0,
                  attached: el.isConnected,
                  disabled: Boolean(el.disabled) || el.getAttribute('aria-disabled') === 'true',
                  checked: (el.type === 'checkbox' || el.type === 'radio') ? Boolean(el.checked) : null,
                  bbox: (r.width > 0 || r.height > 0) ? {{ x: r.x, y: r.y, width: r.width, height: r.height }} : null,
                  visibility: {{
                    display_none: cs.display === 'none',
                    visibility_hidden: cs.visibility === 'hidden' || cs.visibility === 'collapse',
                    opacity: Number.isFinite(parseFloat(cs.opacity)) ? parseFloat(cs.opacity) : 1.0,
                    aria_hidden: el.getAttribute('aria-hidden') === 'true'
                  }}
                }});
              }}
              return JSON.stringify({{ url: location.href, title: document.title || '', nodes: out }});
            }})({sel_json}, {prefix_json})"#
        );
        let val = self.cdp_eval_value(&js)?;
        let raw = val
            .as_str()
            .ok_or_else(|| AutomationError::Io("CSS probe did not return JSON".into()))?;
        let payload: RawDomProbePayload = serde_json::from_str(raw)
            .map_err(|e| AutomationError::Io(format!("CSS probe JSON parse failed: {e}")))?;
        Ok(payload
            .nodes
            .into_iter()
            .map(|n| raw_node_to_probe(&n, &payload.url, self.target.document_revision, None))
            .collect())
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

        for (seg_idx, seg) in segments.iter().enumerate() {
            if let Some(parents) = &current_parents
                && parents.is_empty()
            {
                return Ok(Vec::new());
            }

            let mut candidates = match &seg.atom {
                SelectorAtom::Css { selector } => {
                    self.probe_css_selector(selector, &format!("css{seg_idx}_"))?
                }
                _ => {
                    if dom_cache.is_none() {
                        *dom_cache = Some(self.probe_dom()?);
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

    fn find_element_script(node_id: &str) -> String {
        let id_json = serde_json::to_string(node_id).unwrap_or_else(|_| "\"\"".to_owned());
        format!(
            r#"function findDeep(root, id) {{
              const direct = root.querySelector('[data-omasium-node="' + id + '"]');
              if (direct) return direct;
              for (const el of root.querySelectorAll('*')) {{
                if (el.shadowRoot) {{
                  const sub = findDeep(el.shadowRoot, id);
                  if (sub) return sub;
                }}
              }}
              return null;
            }}
            const el = findDeep(document, {id_json});"#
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
        frame_id: "main".to_owned(),
        frame_url: Some(frame_url.to_owned()),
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
            let target_node_id = if let Some(snap) = snapshot {
                snap.resolve_ref(&canonical, document_revision)?
                    .node_id
                    .clone()
            } else {
                // Allow direct `@eN` 1-based lookup against freshly probed nodes when called in one shot.
                let idx = canonical
                    .strip_prefix("@e")
                    .and_then(|s| s.parse::<usize>().ok())
                    .and_then(|n| n.checked_sub(1))
                    .ok_or_else(|| AutomationError::NotFound {
                        locator: canonical.clone(),
                    })?;
                nodes.get(idx).map(|n| n.node_id.clone()).ok_or_else(|| {
                    AutomationError::NotFound {
                        locator: canonical.clone(),
                    }
                })?
            };
            nodes
                .iter()
                .filter(|n| n.node_id == target_node_id)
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

    fn snapshot(&mut self, tab_id: &str) -> Result<AriaSnapshot, AutomationError> {
        self.check_tab(tab_id)?;
        let payload = self.probe_dom()?;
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
                ref_id: String::new(),
                node_id: n.node_id,
                frame_id: "main".to_owned(),
                role: n.role,
                name: normalize_ws(&n.name),
                value: n.value,
                disabled: n.disabled,
                checked: n.checked,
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
        Ok(snap)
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
            Some(self.probe_dom()?)
        } else {
            None
        };
        self.resolve_segments_scoped(tab_id, &locator.segments, None, &mut dom_cache)
    }

    fn advance_frame(&mut self, _tab_id: &str) {
        std::thread::sleep(Duration::from_millis(16));
    }

    fn hit_test(&self, tab_id: &str, _frame_id: &str, x: f64, y: f64) -> Option<String> {
        self.check_tab(tab_id).ok()?;
        let js = format!(
            r#"(function(x, y) {{
              let el = document.elementFromPoint(x, y);
              while (el && el.shadowRoot) {{
                const deeper = el.shadowRoot.elementFromPoint(x, y);
                if (!deeper || deeper === el) break;
                el = deeper;
              }}
              let cur = el;
              while (cur) {{
                const id = cur.getAttribute && cur.getAttribute('data-omasium-node');
                if (id) return id;
                cur = cur.parentElement || (cur.getRootNode && cur.getRootNode().host) || null;
              }}
              return null;
            }})({x}, {y})"#
        );
        self.cdp_eval_value(&js)
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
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
        let a = serde_json::to_string(ancestor_id).unwrap_or_else(|_| "\"\"".into());
        let c = serde_json::to_string(candidate_id).unwrap_or_else(|_| "\"\"".into());
        let js = format!(
            r#"(function(a, c) {{
              function findDeep(root, id) {{
                const direct = root.querySelector('[data-omasium-node="' + id + '"]');
                if (direct) return direct;
                for (const el of root.querySelectorAll('*')) {{
                  if (el.shadowRoot) {{
                    const sub = findDeep(el.shadowRoot, id);
                    if (sub) return sub;
                  }}
                }}
                return null;
              }}
              const anc = findDeep(document, a);
              const cand = findDeep(document, c);
              if (!anc || !cand) return false;
              if (anc === cand || anc.contains(cand)) return true;
              let cur = cand;
              while (cur) {{
                if (cur === anc) return true;
                cur = cur.parentNode || cur.host || null;
              }}
              return false;
            }})({a}, {c})"#
        );
        self.cdp_eval_value(&js)
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    fn dispatch_click(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let (cx, cy) = target.point;
        for (ev_type, click_count) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 1)]
        {
            let _ = self
                .bridge
                .call(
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
                    Duration::from_secs(3),
                )
                .map_err(AutomationError::Io)?;
        }
        Ok(())
    }

    fn dispatch_fill(&mut self, target: &ActionTarget, value: &str) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let find = Self::find_element_script(&target.node_id);
        let val_json =
            serde_json::to_string(value).map_err(|e| AutomationError::Io(e.to_string()))?;
        let js = format!(
            r#"(function(val) {{
              {find}
              if (!el) return false;
              el.focus();
              const proto = el.tagName === 'TEXTAREA'
                ? window.HTMLTextAreaElement.prototype
                : window.HTMLInputElement.prototype;
              const desc = Object.getOwnPropertyDescriptor(proto, 'value');
              if (desc && desc.set) desc.set.call(el, val);
              else el.value = val;
              el.dispatchEvent(new Event('input', {{ bubbles: true }}));
              el.dispatchEvent(new Event('change', {{ bubbles: true }}));
              return true;
            }})({val_json})"#
        );
        let ok = self.cdp_eval_value(&js)?.as_bool().unwrap_or(false);
        if !ok {
            return Err(AutomationError::NotFound {
                locator: target.node_id.clone(),
            });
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
        self.dispatch_focus(target)?;
        let (code, vk) = map_dom_key_to_cdp(key);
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
        let find = Self::find_element_script(&target.node_id);
        let js = format!(
            r#"(function(desired) {{
              {find}
              if (!el) return false;
              if (Boolean(el.checked) !== desired) el.click();
              return true;
            }})({checked})"#
        );
        let ok = self.cdp_eval_value(&js)?.as_bool().unwrap_or(false);
        if !ok {
            return Err(AutomationError::NotFound {
                locator: target.node_id.clone(),
            });
        }
        Ok(())
    }

    fn dispatch_hover(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let (cx, cy) = target.point;
        let _ = self
            .bridge
            .call(
                &self.sender,
                self.target.view_id,
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": cx, "y": cy }),
                None,
                Duration::from_secs(3),
            )
            .map_err(AutomationError::Io)?;
        Ok(())
    }

    fn dispatch_focus(&mut self, target: &ActionTarget) -> Result<(), AutomationError> {
        self.check_tab(&target.tab_id)?;
        let find = Self::find_element_script(&target.node_id);
        let js = format!(
            r#"(function() {{
              {find}
              if (!el) return false;
              el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
              el.focus();
              return true;
            }})()"#
        );
        let _ = self.cdp_eval_value(&js)?;
        Ok(())
    }

    fn read_text_content(&self, target: &ActionTarget) -> Result<Option<String>, AutomationError> {
        self.check_tab(&target.tab_id)?;
        let find = Self::find_element_script(&target.node_id);
        let js = format!(
            r#"(function() {{
              {find}
              if (!el) return null;
              return (el.innerText || el.textContent || '').trim();
            }})()"#
        );
        Ok(self.cdp_eval_value(&js)?.as_str().map(ToOwned::to_owned))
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
        let reply = self
            .bridge
            .call(
                &self.sender,
                self.target.view_id,
                "Page.captureScreenshot",
                json!({ "format": fmt }),
                None,
                Duration::from_secs(5),
            )
            .map_err(AutomationError::Io)?;
        let data_b64 = reply
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let bytes = base64_decode_simple(data_b64);
        let bytes_len = bytes.len();
        let (width, height) = parse_image_dimensions(&bytes);
        let sha = sha256_hex(&bytes);
        if let Some(path) = &opts.path {
            std::fs::write(path, &bytes)
                .map_err(|e| AutomationError::Io(format!("failed writing screenshot: {e}")))?;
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
        Err(AutomationError::Unsupported(
            "page event subscription requires DevTools event streaming in omasium-cef".into(),
        ))
    }

    fn unsubscribe_events(&mut self, _tab_id: &str, _sub_id: EventSubscriptionId) {}

    fn poll_events(&mut self, _tab_id: &str, _sub_id: EventSubscriptionId) -> Vec<PageEvent> {
        Vec::new()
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

/// Returns `true` when `action` is an async live CDP automation action handled by [`spawn_live_automation_action`].
#[must_use]
pub fn is_live_automation_action(action: &str) -> bool {
    matches!(
        action,
        "page.snapshot"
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
pub fn spawn_live_automation_action(
    caller: CallerIdentity,
    req: ActionRequest,
    target: LiveTabTarget,
    bridge: Arc<LiveCdpBridge>,
    sender: HostSender,
    workflows_dir: Option<PathBuf>,
    reply_tx: mpsc::SyncSender<ActionResponse>,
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
        "page.snapshot" => match backend.snapshot(&target.tab_id) {
            Ok(snap) => ActionResponse::ok(
                req,
                json!({
                    "tab_id": snap.tab_id,
                    "url": snap.url,
                    "title": snap.title,
                    "document_revision": snap.document_revision,
                    "node_count": snap.nodes.len(),
                    "compact": snap.to_compact_text(),
                    "nodes": snap.nodes,
                }),
            ),
            Err(err) => automation_err_response(req, err),
        },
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
                        "locator": outcome.target.locator_summary,
                        "point": outcome.target.point,
                        "frames_observed": outcome.frames_observed,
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
            let locator =
                parse_locator_from_args(&req.args).unwrap_or_else(|_| Locator::from_css("body"));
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
        "page.wait" => {
            if let Some(url_pattern) = req.args.get("url").and_then(Value::as_str) {
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                loop {
                    match backend.tab_meta(&target.tab_id) {
                        Ok(meta) if meta.url.contains(url_pattern) => {
                            return ActionResponse::ok(
                                req,
                                json!({ "matched": true, "url": meta.url }),
                            );
                        }
                        Ok(_) if Instant::now() < deadline => {
                            backend.advance_frame(&target.tab_id);
                        }
                        Ok(meta) => {
                            return ActionResponse::err(
                                req,
                                ActionStatus::Timeout,
                                "wait_timeout",
                                format!(
                                    "timed out waiting for URL matching '{url_pattern}' (current: '{}')",
                                    meta.url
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
    ActionResponse::err(req, status, "automation_error", err.to_string())
}

fn map_dom_key_to_cdp(key: &str) -> (&'static str, i32) {
    match key {
        "Enter" => ("Enter", 13),
        "Escape" => ("Escape", 27),
        "Tab" => ("Tab", 9),
        "Backspace" => ("Backspace", 8),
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
                node_id: "n1".into(),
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
                bbox: Some(BoundingBox::new(10.0, 10.0, 120.0, 20.0)),
                visibility: ComputedVisibility::default(),
            },
            RawDomNode {
                node_id: "n2".into(),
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
    fn live_cdp_unsupported_event_and_route_methods_return_explicit_unsupported_error() {
        let bridge = Arc::new(LiveCdpBridge::new());
        let host = MockCdpHost::new(Arc::clone(&bridge), |_, _, _, _| None);
        let mut backend = LiveCdpPageBackend::with_sender(bridge, host, sample_target());

        assert!(matches!(
            backend.subscribe_events("tab_1"),
            Err(AutomationError::Unsupported(ref msg)) if msg.contains("omasium-cef")
        ));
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
            let value = if expr == LIVE_DOM_PROBE_JS {
                Value::String(dom_nodes.to_string())
            } else if expr.contains("queryAllDeep") && expr.contains("\".card\"") {
                Value::String(card_css_nodes.to_string())
            } else if expr.contains("const anc = findDeep(document, a);") {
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
}
