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
    pub fn call(
        &self,
        sender: &HostSender,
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

        sender.send(&HostCommand::ExecuteCdp {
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

/// Live `omasium_automation::PageBackend` executing against a real visible CEF tab
/// via in-process `HostCommand::ExecuteCdp` → `HelperExtensionEvent::CdpResponse`.
pub struct LiveCdpPageBackend {
    bridge: Arc<LiveCdpBridge>,
    sender: HostSender,
    target: LiveTabTarget,
    last_snapshot: Option<AriaSnapshot>,
    next_sub_id: u64,
    next_route_id: u64,
}

impl LiveCdpPageBackend {
    pub fn new(bridge: Arc<LiveCdpBridge>, sender: HostSender, target: LiveTabTarget) -> Self {
        Self {
            bridge,
            sender,
            target,
            last_snapshot: None,
            next_sub_id: 1,
            next_route_id: 1,
        }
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

    fn probe_css_selector(&self, selector: &str) -> Result<Vec<ElementProbe>, AutomationError> {
        let sel_json = serde_json::to_string(selector)
            .map_err(|e| AutomationError::InvalidLocator(e.to_string()))?;
        let js = format!(
            r#"(function(sel) {{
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
                  nodeId = 'css' + seq;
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
            }})({sel_json})"#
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

fn match_segment_against_nodes(
    seg: &LocatorSegment,
    nodes: &[RawDomNode],
    frame_url: &str,
    document_revision: u64,
    snapshot: Option<&AriaSnapshot>,
) -> Result<Vec<ElementProbe>, AutomationError> {
    let mut matched: Vec<ElementProbe> = match &seg.atom {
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

impl PageBackend for LiveCdpPageBackend {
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
        self.check_tab(tab_id)?;
        let _ = self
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
        self.target.url = url.to_owned();
        self.target.document_revision = self.target.document_revision.saturating_add(1);
        self.last_snapshot = None;
        Ok(NavigationResult {
            tab_id: self.target.tab_id.clone(),
            url: self.target.url.clone(),
            title: self.target.title.clone(),
            document_revision: self.target.document_revision,
            http_status: 200,
        })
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
        let Some(last_seg) = locator.segments.last() else {
            return Err(AutomationError::InvalidLocator("empty locator".into()));
        };
        if let SelectorAtom::Css { selector } = &last_seg.atom {
            let mut matched = self.probe_css_selector(selector)?;
            if let Some(nth) = last_seg.nth {
                matched = nth.select(matched);
            }
            return Ok(matched);
        }
        let payload = self.probe_dom()?;
        match_segment_against_nodes(
            last_seg,
            &payload.nodes,
            &payload.url,
            self.target.document_revision,
            self.last_snapshot.as_ref(),
        )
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
              return Boolean(anc && cand && (anc === cand || anc.contains(cand)));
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
        let sha = format!("{:016x}", fnv1a_hash(&bytes));
        if let Some(path) = &opts.path {
            std::fs::write(path, &bytes)
                .map_err(|e| AutomationError::Io(format!("failed writing screenshot: {e}")))?;
        }
        Ok(ScreenshotArtifact {
            mime_type: format!("image/{fmt}"),
            width: 0,
            height: 0,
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
        let id = EventSubscriptionId(self.next_sub_id);
        self.next_sub_id += 1;
        Ok(id)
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
        let id = RouteId(self.next_route_id);
        self.next_route_id += 1;
        Ok(id)
    }

    fn remove_route(&mut self, _tab_id: &str, _route_id: RouteId) -> bool {
        false
    }

    fn dispatch_network_request(
        &mut self,
        _tab_id: &str,
        _request: NetworkRequest,
    ) -> Result<Option<NetworkResponse>, AutomationError> {
        Ok(None)
    }

    fn pop_pending_route(&mut self, _tab_id: &str) -> Option<PendingRouteRequest> {
        None
    }

    fn complete_pending_route(
        &mut self,
        _tab_id: &str,
        _pending_id: u64,
        _action: RouteAction,
    ) -> Result<NetworkResponse, AutomationError> {
        Err(AutomationError::Unsupported(
            "pending network route completion is unavailable in live CDP backend".into(),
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

fn fnv1a_hash(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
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
}
