//! Live CEF 158 Document-Start WebAuthn V8 Interceptor & Trusted Browser-Process
//! IPC Bridge (`BWB-1691`, `docs/auth-extensions.md` §4.2).
//!
//! Architecture:
//! - Injects the document-start adapter + [`omasium_webauthn::webauthn_bridge_js()`]
//!   via CDP `Page.addScriptToEvaluateOnNewDocument` alongside Shield scriptlets
//!   so interception runs before any page `<script>` and is immune to page CSP.
//! - Exposes Chromium CDP bindings (`__omasiumWebAuthnInvoke`, `__omasiumWebAuthnCancel`)
//!   and NEVER trusts page-supplied origin strings: `frame_url`, `cross_origin`,
//!   and `Permissions-Policy` state are captured strictly in the trusted browser
//!   process from `CefFrame::url()`, `Page.frameNavigated`, `Runtime.executionContextCreated`,
//!   and `Page.getPermissionsPolicyState`.
//! - Delivers `HostCommand::WebAuthnResolve` / `WebAuthnReject` /
//!   `WebAuthnFallbackToChromium` directly back into the originating
//!   `executionContextId`'s pending Promise via CDP `Runtime.evaluate`.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, Ordering},
};

use cef::*;
use omasium_webauthn::{
    BridgeCancelMessage, BridgeInvokeMessage, BridgeOperationKind, BridgeReplyMessage,
    validate_origin, webauthn_bridge_js,
};
use serde_json::{Value, json};

use super::host_protocol::HelperExtensionEvent;

const BINDING_INVOKE: &str = "__omasiumWebAuthnInvoke";
const BINDING_CANCEL: &str = "__omasiumWebAuthnCancel";
const MAX_REQUEST_ID_LEN: usize = 128;

/// Event callback forwarding WebAuthn IPC events onto `omasium-cef`'s control socket.
pub type WebAuthnEmitter = Arc<dyn Fn(HelperExtensionEvent) + Send + Sync>;

/// Document-start JS adapter exposing `globalThis.__omasiumWebAuthnBridge` backed
/// by Chromium CDP `Runtime.addBinding` (`__omasiumWebAuthnInvoke` / `__omasiumWebAuthnCancel`)
/// and a non-enumerable Symbol delivery hook invoked strictly from the browser process.
const WEBAUTHN_CDP_ADAPTER_JS: &str = r#"(function omasiumWebAuthnCdpAdapter() {
  "use strict";
  const ADAPTER_SYM = Symbol.for("omasium.webauthn.cdp_adapter.installed");
  const DELIVER_SYM = Symbol.for("omasium.webauthn.deliver");
  if (globalThis[ADAPTER_SYM]) {
    return;
  }
  const pending = new Map();
  Object.defineProperty(globalThis, ADAPTER_SYM, {
    value: true,
    configurable: false,
    enumerable: false,
    writable: false,
  });
  Object.defineProperty(globalThis, DELIVER_SYM, {
    value: function deliver(ceremonyId, reply) {
      const entry = pending.get(ceremonyId);
      if (!entry) {
        return false;
      }
      pending.delete(ceremonyId);
      entry.resolve(reply);
      return true;
    },
    configurable: false,
    enumerable: false,
    writable: false,
  });

  const bridge = Object.freeze({
    invoke(message) {
      if (typeof globalThis.__omasiumWebAuthnInvoke !== "function") {
        return Promise.resolve({ action: "fallback_chromium" });
      }
      return new Promise((resolve, reject) => {
        pending.set(message.ceremonyId, { resolve, reject });
        try {
          globalThis.__omasiumWebAuthnInvoke(JSON.stringify(message));
        } catch (err) {
          pending.delete(message.ceremonyId);
          reject(err);
        }
      });
    },
    cancel(message) {
      const entry = pending.get(message.ceremonyId);
      if (entry) {
        pending.delete(message.ceremonyId);
        entry.reject(new DOMException("The operation was aborted.", "AbortError"));
      }
      if (typeof globalThis.__omasiumWebAuthnCancel === "function") {
        try {
          globalThis.__omasiumWebAuthnCancel(JSON.stringify(message));
        } catch (_) {}
      }
    },
  });

  Object.defineProperty(globalThis, "__omasiumWebAuthnBridge", {
    value: bridge,
    configurable: false,
    enumerable: false,
    writable: false,
  });
})();
"#;

/// Build the complete document-start script combining the CDP Promise adapter
/// with [`omasium_webauthn::webauthn_bridge_js()`].
#[must_use]
pub fn build_document_start_webauthn_script() -> String {
    let mut out =
        String::with_capacity(WEBAUTHN_CDP_ADAPTER_JS.len() + webauthn_bridge_js().len() + 2);
    out.push_str(WEBAUTHN_CDP_ADAPTER_JS);
    out.push('\n');
    out.push_str(webauthn_bridge_js());
    out
}

#[derive(Clone, Debug)]
struct TrackedFrame {
    url: String,
    parent_id: Option<String>,
}

#[derive(Clone, Debug)]
struct TrackedContext {
    frame_id: Option<String>,
    origin: String,
}

#[derive(Clone, Debug)]
struct PendingWebAuthnRequest {
    execution_context_id: i64,
    handed_off: bool,
}

#[derive(Clone, Debug)]
struct PendingPolicyCheck {
    request_id: String,
    view_id: u64,
    frame_url: String,
    request_json: String,
    required_feature: &'static str,
}

#[derive(Default)]
struct ViewWebAuthnState {
    main_frame_url: Option<String>,
    main_frame_id: Option<String>,
    frames: HashMap<String, TrackedFrame>,
    contexts: HashMap<i64, TrackedContext>,
    pending_requests: HashMap<String, PendingWebAuthnRequest>,
    pending_policy_checks: HashMap<i32, PendingPolicyCheck>,
}

/// Process-wide WebAuthn IPC runtime shared across all views in `omasium-cef`.
pub struct WebAuthnRuntime {
    emit: WebAuthnEmitter,
    views: Mutex<HashMap<u64, ViewWebAuthnState>>,
    next_cdp_id: AtomicI32,
}

impl WebAuthnRuntime {
    pub fn new(emit: WebAuthnEmitter) -> Arc<Self> {
        Arc::new(Self {
            emit,
            views: Mutex::new(HashMap::new()),
            next_cdp_id: AtomicI32::new(300_000),
        })
    }

    /// Attach a per-view CDP observer, register WebAuthn native bindings, and
    /// install `webauthn_bridge_js()` at document start via `Page.addScriptToEvaluateOnNewDocument`.
    pub fn attach_observer(
        self: &Arc<Self>,
        view_id: u64,
        initial_url: &str,
        host: &BrowserHost,
    ) -> Option<Registration> {
        {
            let mut map = self.views.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            if !initial_url.is_empty() {
                entry.main_frame_url = Some(initial_url.to_owned());
            }
        }
        let mut observer = WebAuthnCdpObserver::new(Arc::clone(self), view_id);
        let reg = host.add_dev_tools_message_observer(Some(&mut observer));
        self.send_cdp_fire_and_forget(host, "Page.enable", json!({}));
        self.send_cdp_fire_and_forget(host, "Runtime.enable", json!({}));
        self.send_cdp_fire_and_forget(
            host,
            "Runtime.addBinding",
            json!({ "name": BINDING_INVOKE }),
        );
        self.send_cdp_fire_and_forget(
            host,
            "Runtime.addBinding",
            json!({ "name": BINDING_CANCEL }),
        );
        self.send_cdp_fire_and_forget(
            host,
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": build_document_start_webauthn_script() }),
        );
        reg
    }

    /// Update the trusted main-frame URL on `OnLoadStart` and abort any ceremonies
    /// belonging to the replaced document.
    pub fn on_document_committed(&self, view_id: u64, committed_url: &str) {
        let aborted: Vec<String> = {
            let mut map = self.views.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            entry.main_frame_url = Some(committed_url.to_owned());
            entry.pending_policy_checks.clear();
            entry.pending_requests.drain().map(|(id, _)| id).collect()
        };
        for request_id in aborted {
            (self.emit)(HelperExtensionEvent::WebAuthnAborted {
                request_id,
                view_id,
            });
        }
    }

    /// Clean up per-view tracking maps when a view closes and abort any in-flight ceremonies.
    pub fn unregister_view(&self, view_id: u64) {
        let aborted: Vec<String> = {
            let mut map = self.views.lock().unwrap();
            map.remove(&view_id)
                .map(|v| v.pending_requests.into_keys().collect())
                .unwrap_or_default()
        };
        for request_id in aborted {
            (self.emit)(HelperExtensionEvent::WebAuthnAborted {
                request_id,
                view_id,
            });
        }
    }

    /// Deliver `HostCommand::WebAuthnResolve` into the originating execution context's Promise.
    pub fn deliver_resolve(
        &self,
        view_id: u64,
        request_id: &str,
        response_json: &str,
        host: &BrowserHost,
    ) {
        let Some(ctx_id) = self.take_pending_context(view_id, request_id) else {
            return;
        };
        let reply = match serde_json::from_str::<Value>(response_json) {
            Ok(cred) => json!({
                "action": "complete",
                "credential": cred,
            }),
            Err(err) => json!({
                "action": "error",
                "name": "UnknownError",
                "message": format!("Invalid WebAuthn credential JSON: {err}"),
            }),
        };
        self.evaluate_deliver(host, ctx_id, request_id, &reply);
    }

    /// Deliver `HostCommand::WebAuthnReject` (`DOMException`) into the originating Promise.
    pub fn deliver_reject(
        &self,
        view_id: u64,
        request_id: &str,
        dom_error_name: &str,
        message: &str,
        host: &BrowserHost,
    ) {
        let Some(ctx_id) = self.take_pending_context(view_id, request_id) else {
            return;
        };
        let reply = BridgeReplyMessage::Error {
            name: dom_error_name.to_owned(),
            message: message.to_owned(),
        };
        if let Ok(val) = serde_json::to_value(&reply) {
            self.evaluate_deliver(host, ctx_id, request_id, &val);
        }
    }

    /// Deliver `HostCommand::WebAuthnFallbackToChromium` into the originating Promise so
    /// the page's untouched original options replay cleanly into Chromium's native dialog.
    pub fn deliver_fallback_to_chromium(&self, view_id: u64, request_id: &str, host: &BrowserHost) {
        // Retain the context until the native promise settles. Context destruction
        // and navigation must also release the shell's Private Step guard.
        let ctx_id = {
            let mut views = self.views.lock().unwrap();
            let Some(pending) = views
                .get_mut(&view_id)
                .and_then(|v| v.pending_requests.get_mut(request_id))
            else {
                return;
            };
            if pending.handed_off {
                return;
            }
            pending.handed_off = true;
            pending.execution_context_id
        };
        if let Ok(val) = serde_json::to_value(&BridgeReplyMessage::FallbackChromium) {
            self.evaluate_deliver(host, ctx_id, request_id, &val);
        }
    }

    fn take_pending_context(&self, view_id: u64, request_id: &str) -> Option<i64> {
        let mut map = self.views.lock().unwrap();
        let entry = map.get_mut(&view_id)?;
        entry
            .pending_policy_checks
            .retain(|_, check| check.request_id != request_id);
        entry
            .pending_requests
            .remove(request_id)
            .map(|pending| pending.execution_context_id)
    }

    fn evaluate_deliver(
        &self,
        host: &BrowserHost,
        execution_context_id: i64,
        request_id: &str,
        reply: &Value,
    ) {
        let Ok(expression) = build_deliver_expression(request_id, reply) else {
            return;
        };
        self.send_cdp_fire_and_forget(
            host,
            "Runtime.evaluate",
            json!({
                "contextId": execution_context_id,
                "expression": expression,
                "returnByValue": true,
            }),
        );
    }

    fn send_cdp_fire_and_forget(&self, host: &BrowserHost, method: &str, params: Value) -> i32 {
        let cdp_id = self.next_cdp_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "id": cdp_id,
            "method": method,
            "params": params,
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let _ = host.send_dev_tools_message(Some(&bytes));
        }
        cdp_id
    }

    fn handle_cdp_event(
        &self,
        view_id: u64,
        browser: Option<&mut Browser>,
        method: &str,
        params: &[u8],
    ) {
        let Ok(parsed) = serde_json::from_slice::<Value>(params) else {
            return;
        };
        match method {
            "Runtime.executionContextCreated" => {
                self.on_execution_context_created(view_id, &parsed);
            }
            "Runtime.executionContextDestroyed" => {
                if let Some(ctx_id) = parsed.get("executionContextId").and_then(Value::as_i64) {
                    self.on_execution_context_destroyed(view_id, ctx_id);
                }
            }
            "Runtime.executionContextsCleared" => {
                self.on_execution_contexts_cleared(view_id);
            }
            "Page.frameNavigated" => {
                self.on_frame_navigated(view_id, &parsed);
            }
            "Runtime.bindingCalled" => {
                self.on_binding_called(view_id, browser, &parsed);
            }
            _ => {}
        }
    }

    fn handle_cdp_method_result(
        &self,
        view_id: u64,
        message_id: i32,
        success: bool,
        result_bytes: Option<&[u8]>,
    ) {
        let check = {
            let mut map = self.views.lock().unwrap();
            map.get_mut(&view_id)
                .and_then(|v| v.pending_policy_checks.remove(&message_id))
        };
        let Some(check) = check else {
            return;
        };
        let still_pending = {
            let map = self.views.lock().unwrap();
            map.get(&view_id)
                .is_some_and(|v| v.pending_requests.contains_key(&check.request_id))
        };
        if !still_pending {
            return;
        }
        // Fail closed (`false`) for cross-origin iframes unless CDP explicitly confirms
        // `Permissions-Policy` allows the requested WebAuthn feature.
        let allowed = success
            && result_bytes
                .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
                .is_some_and(|val| permissions_policy_state_allows(&val, check.required_feature));
        (self.emit)(HelperExtensionEvent::WebAuthnRequest {
            request_id: check.request_id,
            view_id: check.view_id,
            frame_url: check.frame_url,
            cross_origin: true,
            permissions_policy_allowed: allowed,
            request_json: check.request_json,
        });
    }

    fn on_execution_context_created(&self, view_id: u64, parsed: &Value) {
        let Some(ctx) = parsed.get("context") else {
            return;
        };
        let Some(id) = ctx.get("id").and_then(Value::as_i64) else {
            return;
        };
        let origin = ctx
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let frame_id = ctx
            .get("auxData")
            .and_then(|aux| aux.get("frameId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut map = self.views.lock().unwrap();
        let entry = map.entry(view_id).or_default();
        entry
            .contexts
            .insert(id, TrackedContext { frame_id, origin });
    }

    fn on_execution_context_destroyed(&self, view_id: u64, ctx_id: i64) {
        let aborted: Vec<String> = {
            let mut map = self.views.lock().unwrap();
            let Some(entry) = map.get_mut(&view_id) else {
                return;
            };
            entry.contexts.remove(&ctx_id);
            let matching: Vec<String> = entry
                .pending_requests
                .iter()
                .filter(|(_, req)| req.execution_context_id == ctx_id)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &matching {
                entry.pending_requests.remove(id);
                entry
                    .pending_policy_checks
                    .retain(|_, check| check.request_id != *id);
            }
            matching
        };
        for request_id in aborted {
            (self.emit)(HelperExtensionEvent::WebAuthnAborted {
                request_id,
                view_id,
            });
        }
    }

    fn on_execution_contexts_cleared(&self, view_id: u64) {
        let aborted: Vec<String> = {
            let mut map = self.views.lock().unwrap();
            let Some(entry) = map.get_mut(&view_id) else {
                return;
            };
            entry.contexts.clear();
            entry.pending_policy_checks.clear();
            entry.pending_requests.drain().map(|(id, _)| id).collect()
        };
        for request_id in aborted {
            (self.emit)(HelperExtensionEvent::WebAuthnAborted {
                request_id,
                view_id,
            });
        }
    }

    fn on_frame_navigated(&self, view_id: u64, parsed: &Value) {
        let Some(frame) = parsed.get("frame") else {
            return;
        };
        let Some(frame_id) = frame.get("id").and_then(Value::as_str) else {
            return;
        };
        let url = frame
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let parent_id = frame
            .get("parentId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mut map = self.views.lock().unwrap();
        let entry = map.entry(view_id).or_default();
        if parent_id.is_none() {
            entry.main_frame_id = Some(frame_id.to_owned());
            if !url.is_empty() {
                entry.main_frame_url = Some(url.clone());
            }
        }
        entry
            .frames
            .insert(frame_id.to_owned(), TrackedFrame { url, parent_id });
    }

    fn on_binding_called(&self, view_id: u64, browser: Option<&mut Browser>, parsed: &Value) {
        let Some(name) = parsed.get("name").and_then(Value::as_str) else {
            return;
        };
        let Some(payload) = parsed.get("payload").and_then(Value::as_str) else {
            return;
        };
        let Some(execution_context_id) = parsed.get("executionContextId").and_then(Value::as_i64)
        else {
            return;
        };

        if name == BINDING_CANCEL {
            let Ok(cancel) = serde_json::from_str::<BridgeCancelMessage>(payload) else {
                return;
            };
            let removed = {
                let mut views = self.views.lock().unwrap();
                let Some(entry) = views.get_mut(&view_id) else {
                    return;
                };
                if !entry
                    .pending_requests
                    .get(&cancel.ceremony_id)
                    .is_some_and(|p| p.execution_context_id == execution_context_id)
                {
                    return;
                }
                entry
                    .pending_policy_checks
                    .retain(|_, c| c.request_id != cancel.ceremony_id);
                entry.pending_requests.remove(&cancel.ceremony_id)
            };
            if removed.is_some() {
                (self.emit)(HelperExtensionEvent::WebAuthnAborted {
                    request_id: cancel.ceremony_id,
                    view_id,
                });
            }
            return;
        }

        if name != BINDING_INVOKE {
            return;
        }

        let Ok(invoke) = serde_json::from_str::<BridgeInvokeMessage>(payload) else {
            if let Some(host) = browser.as_deref().and_then(|b| b.host()) {
                // Best-effort error reply if malformed invoke carried a ceremonyId.
                if let Ok(raw) = serde_json::from_str::<Value>(payload)
                    && let Some(cid) = raw.get("ceremonyId").and_then(Value::as_str)
                {
                    let reply = json!({
                        "action": "error",
                        "name": "TypeError",
                        "message": "Malformed WebAuthn request payload",
                    });
                    self.evaluate_deliver(&host, execution_context_id, cid, &reply);
                }
            }
            return;
        };

        if invoke.ceremony_id.is_empty() || invoke.ceremony_id.len() > MAX_REQUEST_ID_LEN {
            return;
        }

        // Capture the trusted main-frame URL directly from CEF's browser-process Frame handle!
        let cef_main_url = browser
            .as_deref()
            .and_then(|b| b.main_frame())
            .map(|f| CefString::from(&f.url()).to_string())
            .filter(|u| !u.is_empty());

        let (frame_url, frame_id_opt, cross_origin, duplicate) = {
            let mut map = self.views.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            if let Some(ref url) = cef_main_url {
                entry.main_frame_url = Some(url.clone());
            }
            if entry.pending_requests.contains_key(&invoke.ceremony_id) {
                (String::new(), None, false, true)
            } else {
                let (resolved_url, frame_id_opt, is_cross) = resolve_trusted_frame_identity(
                    entry,
                    execution_context_id,
                    cef_main_url.as_deref(),
                );
                entry.pending_requests.insert(
                    invoke.ceremony_id.clone(),
                    PendingWebAuthnRequest {
                        execution_context_id,
                        handed_off: false,
                    },
                );
                (resolved_url, frame_id_opt, is_cross, false)
            }
        };

        if duplicate {
            if let Some(host) = browser.and_then(|b| b.host()) {
                let reply = json!({
                    "action": "error",
                    "name": "InvalidStateError",
                    "message": "Duplicate WebAuthn request identifier",
                });
                self.evaluate_deliver(&host, execution_context_id, &invoke.ceremony_id, &reply);
            }
            return;
        }

        let request_json = json!({
            "kind": invoke.kind,
            "publicKey": invoke.public_key,
        })
        .to_string();

        if cross_origin {
            let required_feature = match invoke.kind {
                BridgeOperationKind::Create => "publickey-credentials-create",
                BridgeOperationKind::Get => "publickey-credentials-get",
            };
            if let (Some(frame_id), Some(host)) = (frame_id_opt, browser.and_then(|b| b.host())) {
                let cdp_id = self.send_cdp_fire_and_forget(
                    &host,
                    "Page.getPermissionsPolicyState",
                    json!({ "frameId": frame_id }),
                );
                let mut map = self.views.lock().unwrap();
                if let Some(entry) = map.get_mut(&view_id) {
                    entry.pending_policy_checks.insert(
                        cdp_id,
                        PendingPolicyCheck {
                            request_id: invoke.ceremony_id,
                            view_id,
                            frame_url,
                            request_json,
                            required_feature,
                        },
                    );
                }
                return;
            }
            // Fail closed when a cross-origin frame's Permissions-Policy cannot be verified.
            (self.emit)(HelperExtensionEvent::WebAuthnRequest {
                request_id: invoke.ceremony_id,
                view_id,
                frame_url,
                cross_origin: true,
                permissions_policy_allowed: false,
                request_json,
            });
            return;
        }

        (self.emit)(HelperExtensionEvent::WebAuthnRequest {
            request_id: invoke.ceremony_id,
            view_id,
            frame_url,
            cross_origin: false,
            permissions_policy_allowed: true,
            request_json,
        });
    }
}

/// Resolve the trusted calling frame URL and cross-origin status strictly from
/// CEF / CDP browser-process metadata — NEVER trusting page JavaScript.
fn resolve_trusted_frame_identity(
    state: &ViewWebAuthnState,
    execution_context_id: i64,
    cef_main_url: Option<&str>,
) -> (String, Option<String>, bool) {
    let top_url = cef_main_url
        .filter(|u| !u.is_empty())
        .or(state.main_frame_url.as_deref())
        .unwrap_or("");

    let Some(ctx) = state.contexts.get(&execution_context_id) else {
        return (top_url.to_owned(), state.main_frame_id.clone(), false);
    };

    let frame_id = ctx.frame_id.clone();
    let is_subframe = match (&frame_id, &state.main_frame_id) {
        (Some(fid), Some(main_fid)) => fid != main_fid,
        (Some(fid), None) => state.frames.get(fid).is_some_and(|f| f.parent_id.is_some()),
        (None, _) => false,
    };

    if !is_subframe {
        return (top_url.to_owned(), frame_id, false);
    }

    let subframe_url = frame_id
        .as_deref()
        .and_then(|fid| state.frames.get(fid))
        .map(|f| f.url.as_str())
        .filter(|u| !u.is_empty())
        .or_else(|| {
            let orig = ctx.origin.as_str();
            (!orig.is_empty() && orig != "null").then_some(orig)
        })
        .unwrap_or("");

    let cross_origin = is_cross_origin_pair(subframe_url, top_url);
    (subframe_url.to_owned(), frame_id, cross_origin)
}

/// Compare two trusted URLs to determine whether `frame_url` is cross-origin
/// relative to `top_level_url`. Fails closed (`true`) if either URL cannot be verified.
fn is_cross_origin_pair(frame_url: &str, top_level_url: &str) -> bool {
    if frame_url.is_empty() || top_level_url.is_empty() {
        return true;
    }
    match validate_origin(frame_url, Some(top_level_url)) {
        Ok(validated) => validated.cross_origin,
        Err(_) => true,
    }
}

/// Parse Chromium CDP `Page.getPermissionsPolicyState` response JSON and check
/// whether `required_feature` (`publickey-credentials-create` / `publickey-credentials-get`)
/// is explicitly allowed.
fn permissions_policy_state_allows(cdp_result: &Value, required_feature: &str) -> bool {
    let Some(states) = cdp_result.get("states").and_then(Value::as_array) else {
        return false;
    };
    states.iter().any(|entry| {
        entry.get("feature").and_then(Value::as_str) == Some(required_feature)
            && entry.get("allowed").and_then(Value::as_bool) == Some(true)
    })
}

/// Build a safe, injection-free JS expression invoking the Symbol-keyed delivery hook.
fn build_deliver_expression(request_id: &str, reply: &Value) -> Result<String, serde_json::Error> {
    let id_json = serde_json::to_string(request_id)?;
    let reply_json = serde_json::to_string(reply)?;
    Ok(format!(
        r#"(function(){{const fn=globalThis[Symbol.for("omasium.webauthn.deliver")];if(typeof fn==="function"){{return fn({id_json},{reply_json});}}return false;}})()"#
    ))
}

wrap_dev_tools_message_observer! {
    struct WebAuthnCdpObserver {
        runtime: Arc<WebAuthnRuntime>,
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

        fn on_dev_tools_event(
            &self,
            browser: Option<&mut Browser>,
            method: Option<&CefString>,
            params: Option<&[u8]>,
        ) {
            let Some(method) = method else {
                return;
            };
            let Some(bytes) = params else {
                return;
            };
            self.runtime
                .handle_cdp_event(self.view_id, browser, &method.to_string(), bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_start_script_contains_adapter_and_omasium_webauthn_bridge() {
        let js = build_document_start_webauthn_script();
        assert!(js.contains("__omasiumWebAuthnBridge"));
        assert!(js.contains("__omasiumWebAuthnInvoke"));
        assert!(js.contains("__omasiumWebAuthnCancel"));
        assert!(js.contains("Symbol.for(\"omasium.webauthn.deliver\")"));
        assert!(js.contains("Symbol.for(\"omasium.webauthn.installed\")"));
        assert!(js.contains("CredentialsContainer"));
    }

    #[test]
    fn trusted_frame_identity_never_trusts_page_and_detects_cross_origin_subframes() {
        let mut st = ViewWebAuthnState {
            main_frame_url: Some("https://app.example.com/login".into()),
            main_frame_id: Some("MAIN".into()),
            ..Default::default()
        };
        st.frames.insert(
            "MAIN".into(),
            TrackedFrame {
                url: "https://app.example.com/login".into(),
                parent_id: None,
            },
        );
        st.frames.insert(
            "SUB".into(),
            TrackedFrame {
                url: "https://auth.partner.example/embed".into(),
                parent_id: Some("MAIN".into()),
            },
        );
        st.contexts.insert(
            1,
            TrackedContext {
                frame_id: Some("MAIN".into()),
                origin: "https://app.example.com".into(),
            },
        );
        st.contexts.insert(
            2,
            TrackedContext {
                frame_id: Some("SUB".into()),
                origin: "https://auth.partner.example".into(),
            },
        );

        let (main_url, _, main_cross) =
            resolve_trusted_frame_identity(&st, 1, Some("https://app.example.com/login"));
        assert_eq!(main_url, "https://app.example.com/login");
        assert!(!main_cross);

        let (sub_url, sub_fid, sub_cross) =
            resolve_trusted_frame_identity(&st, 2, Some("https://app.example.com/login"));
        assert_eq!(sub_url, "https://auth.partner.example/embed");
        assert_eq!(sub_fid.as_deref(), Some("SUB"));
        assert!(sub_cross);
    }

    #[test]
    fn permissions_policy_parser_fails_closed_unless_explicitly_allowed() {
        let allowed = json!({
            "states": [
                { "feature": "publickey-credentials-get", "allowed": true },
                { "feature": "publickey-credentials-create", "allowed": false }
            ]
        });
        assert!(permissions_policy_state_allows(
            &allowed,
            "publickey-credentials-get"
        ));
        assert!(!permissions_policy_state_allows(
            &allowed,
            "publickey-credentials-create"
        ));
        assert!(!permissions_policy_state_allows(
            &json!({}),
            "publickey-credentials-get"
        ));
    }
}
