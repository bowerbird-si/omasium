//! Internal In-Process CEF 158 CDP Bridge for Playwright-Grade Automation (`BWB-1595`–`1599`).
//!
//! Dispatches [`HostCommand::ExecuteCdp`] calls strictly over Chromium's in-process
//! `CefBrowserHost::SendDevToolsMessage` + `CefDevToolsMessageObserver` API —
//! ZERO external `--remote-debugging-port` or TCP/WebSocket listener is ever opened.
//!
//! Every request is correlated by a monotonic `cdp_id` (`>= 1_200_000`, disjoint from
//! `A11yBridge` and `ReaderBridgeRuntime`), bounded by a `5_000 ms` CEF UI-thread
//! timeout task, and failed cleanly if the view closes or crashes so automation
//! workers never hang.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, Ordering},
};

use cef::*;
use serde_json::{Value, json};

use super::host_protocol::HelperExtensionEvent;

/// Maximum time an in-process CDP request may wait for Chromium before returning a clean timeout error.
const CDP_CALL_TIMEOUT_MS: i64 = 5_000;

/// Event emitter forwarding `HelperExtensionEvent::CdpResponse` directly onto the control socket.
pub type CdpEmitter = Arc<dyn Fn(HelperExtensionEvent) + Send + Sync>;

#[derive(Clone, Debug)]
enum PendingCdpKind {
    Automation { request_id: u64 },
    WebLifecycle { frozen: bool },
}

#[derive(Clone, Debug)]
struct PendingCdpCall {
    view_id: u64,
    kind: PendingCdpKind,
    method: String,
}

/// Process-wide in-process CDP request/response router shared across all live CEF views.
pub struct AutomationCdpRuntime {
    emit: CdpEmitter,
    pending: Mutex<HashMap<i32, PendingCdpCall>>,
    next_cdp_id: AtomicI32,
}

impl AutomationCdpRuntime {
    pub fn new(emit: CdpEmitter) -> Arc<Self> {
        Arc::new(Self {
            emit,
            pending: Mutex::new(HashMap::new()),
            next_cdp_id: AtomicI32::new(1_200_000),
        })
    }

    /// Attach a lightweight per-view `DevToolsMessageObserver` receiving CDP method replies.
    pub fn attach_observer(
        self: &Arc<Self>,
        view_id: u64,
        host: &BrowserHost,
    ) -> Option<Registration> {
        let mut observer = AutomationCdpObserver::new(Arc::clone(self), view_id);
        host.add_dev_tools_message_observer(Some(&mut observer))
    }

    /// Execute one internal CDP method on `view_id`'s `BrowserHost`.
    pub fn execute_cdp(
        self: &Arc<Self>,
        view_id: u64,
        request_id: u64,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
        browser: Option<&Browser>,
    ) {
        let Some(browser) = browser else {
            self.emit_error(view_id, request_id, "view unavailable");
            return;
        };
        let Some(host) = browser.host() else {
            self.emit_error(view_id, request_id, "browser host unavailable");
            return;
        };

        let cdp_id = self.next_cdp_id.fetch_add(1, Ordering::Relaxed);
        let mut envelope = json!({
            "id": cdp_id,
            "method": method,
            "params": if params.is_null() { json!({}) } else { params.clone() },
        });
        if let Some(sid) = session_id
            && !sid.is_empty()
            && let Some(obj) = envelope.as_object_mut()
        {
            obj.insert("sessionId".to_owned(), Value::String(sid.to_owned()));
        }

        let Ok(bytes) = serde_json::to_vec(&envelope) else {
            self.emit_error(view_id, request_id, "failed to serialize CDP request");
            return;
        };

        self.pending.lock().unwrap().insert(
            cdp_id,
            PendingCdpCall {
                view_id,
                kind: PendingCdpKind::Automation { request_id },
                method: method.to_owned(),
            },
        );

        if method == "Input.dispatchMouseEvent" {
            // Nudge OSR compositor without stealing OS window focus so pointer
            // events can ACK promptly when the view is mapped.
            host.invalidate(PaintElementType::VIEW);
        }

        let sent = host.send_dev_tools_message(Some(&bytes));
        if sent == 0 {
            self.pending.lock().unwrap().remove(&cdp_id);
            self.emit_error(
                view_id,
                request_id,
                &format!("CDP send_dev_tools_message rejected '{method}'"),
            );
            return;
        }

        let mut timeout_task = CdpCallTimeoutTask::new(Arc::clone(self), cdp_id);
        let _ = post_delayed_task(ThreadId::UI, Some(&mut timeout_task), CDP_CALL_TIMEOUT_MS);
    }

    /// Execute Chromium CDP `Page.setWebLifecycleState` on `view_id` and emit a typed
    /// [`HelperExtensionEvent::WebLifecycleStateApplied`] acknowledgement when Chromium replies.
    pub fn set_web_lifecycle_state(
        self: &Arc<Self>,
        view_id: u64,
        frozen: bool,
        browser: Option<&Browser>,
    ) {
        let Some(host) = browser.and_then(|b| b.host()) else {
            (self.emit)(HelperExtensionEvent::WebLifecycleStateApplied {
                view_id,
                frozen,
                ok: false,
            });
            return;
        };
        let cdp_id = self.next_cdp_id.fetch_add(1, Ordering::Relaxed);
        let state = if frozen { "frozen" } else { "active" };
        let envelope = json!({
            "id": cdp_id,
            "method": "Page.setWebLifecycleState",
            "params": { "state": state },
        });
        let Ok(bytes) = serde_json::to_vec(&envelope) else {
            (self.emit)(HelperExtensionEvent::WebLifecycleStateApplied {
                view_id,
                frozen,
                ok: false,
            });
            return;
        };
        self.pending.lock().unwrap().insert(
            cdp_id,
            PendingCdpCall {
                view_id,
                kind: PendingCdpKind::WebLifecycle { frozen },
                method: "Page.setWebLifecycleState".to_owned(),
            },
        );
        if host.send_dev_tools_message(Some(&bytes)) == 0 {
            self.pending.lock().unwrap().remove(&cdp_id);
            (self.emit)(HelperExtensionEvent::WebLifecycleStateApplied {
                view_id,
                frozen,
                ok: false,
            });
            return;
        }
        let mut timeout_task = CdpCallTimeoutTask::new(Arc::clone(self), cdp_id);
        let _ = post_delayed_task(ThreadId::UI, Some(&mut timeout_task), CDP_CALL_TIMEOUT_MS);
    }

    /// Fail any pending CDP calls owned by `view_id` when the view closes or crashes.
    pub fn fail_pending_for_view(&self, view_id: u64, reason: &str) {
        let removed: Vec<PendingCdpCall> = {
            let mut guard = self.pending.lock().unwrap();
            let ids: Vec<i32> = guard
                .iter()
                .filter(|(_, req)| req.view_id == view_id)
                .map(|(&id, _)| id)
                .collect();
            ids.into_iter().filter_map(|id| guard.remove(&id)).collect()
        };
        for req in removed {
            match req.kind {
                PendingCdpKind::Automation { request_id } => {
                    self.emit_error(req.view_id, request_id, reason);
                }
                PendingCdpKind::WebLifecycle { frozen } => {
                    (self.emit)(HelperExtensionEvent::WebLifecycleStateApplied {
                        view_id: req.view_id,
                        frozen,
                        ok: false,
                    });
                }
            }
        }
    }

    fn handle_raw_session_message(&self, view_id: u64, bytes: &[u8]) {
        // Flattened OOPIF session replies (`sessionId` + `id`) can bypass CEF's
        // `on_dev_tools_method_result` callback, so inspect raw messages when they
        // carry a `sessionId` and resolve any matching pending automation request.
        if !bytes.windows(9).any(|w| w == b"sessionId") {
            return;
        }
        let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        if val.get("sessionId").and_then(Value::as_str).is_none() {
            return;
        }
        let Some(message_id) = val
            .get("id")
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
        else {
            return;
        };
        let pending = {
            let mut guard = self.pending.lock().unwrap();
            match guard.get(&message_id) {
                Some(entry) if entry.view_id == view_id => guard.remove(&message_id),
                _ => None,
            }
        };
        let Some(req) = pending else {
            return;
        };
        let PendingCdpKind::Automation { request_id } = req.kind else {
            return;
        };
        if let Some(err) = val.get("error") {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("CDP method '{}' failed", req.method));
            self.emit_error(req.view_id, request_id, &msg);
        } else {
            let result = val.get("result").cloned().unwrap_or_else(|| json!({}));
            (self.emit)(HelperExtensionEvent::CdpResponse {
                view_id: req.view_id,
                request_id,
                ok: true,
                result,
                error: None,
            });
        }
    }

    fn handle_method_result(
        &self,
        view_id: u64,
        message_id: i32,
        success: bool,
        raw_result: Option<&[u8]>,
    ) {
        let pending = {
            let mut guard = self.pending.lock().unwrap();
            match guard.get(&message_id) {
                Some(entry) if entry.view_id == view_id => guard.remove(&message_id),
                _ => None,
            }
        };
        let Some(req) = pending else {
            return;
        };

        match req.kind {
            PendingCdpKind::WebLifecycle { frozen } => {
                (self.emit)(HelperExtensionEvent::WebLifecycleStateApplied {
                    view_id: req.view_id,
                    frozen,
                    ok: success,
                });
            }
            PendingCdpKind::Automation { request_id } => {
                let parsed: Value = raw_result
                    .filter(|b| !b.is_empty())
                    .and_then(|b| serde_json::from_slice(b).ok())
                    .unwrap_or_else(|| json!({}));

                if !success {
                    let msg = parsed
                        .get("message")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| format!("CDP method '{}' failed", req.method));
                    self.emit_error(req.view_id, request_id, &msg);
                    return;
                }

                (self.emit)(HelperExtensionEvent::CdpResponse {
                    view_id: req.view_id,
                    request_id,
                    ok: true,
                    result: parsed,
                    error: None,
                });
            }
        }
    }

    fn handle_timeout(&self, cdp_id: i32) {
        let pending = self.pending.lock().unwrap().remove(&cdp_id);
        if let Some(req) = pending {
            match req.kind {
                PendingCdpKind::Automation { request_id } => {
                    self.emit_error(
                        req.view_id,
                        request_id,
                        &format!(
                            "CDP method '{}' timed out after {} ms",
                            req.method, CDP_CALL_TIMEOUT_MS
                        ),
                    );
                }
                PendingCdpKind::WebLifecycle { frozen } => {
                    (self.emit)(HelperExtensionEvent::WebLifecycleStateApplied {
                        view_id: req.view_id,
                        frozen,
                        ok: false,
                    });
                }
            }
        }
    }

    fn emit_error(&self, view_id: u64, request_id: u64, message: &str) {
        (self.emit)(HelperExtensionEvent::CdpResponse {
            view_id,
            request_id,
            ok: false,
            result: Value::Null,
            error: Some(message.to_owned()),
        });
    }
}

wrap_dev_tools_message_observer! {
    struct AutomationCdpObserver {
        runtime: Arc<AutomationCdpRuntime>,
        view_id: u64,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_message(
            &self,
            _browser: Option<&mut Browser>,
            message: Option<&[u8]>,
        ) -> i32 {
            if let Some(bytes) = message {
                self.runtime.handle_raw_session_message(self.view_id, bytes);
            }
            // Return 0 so CEF continues dispatching to other observers.
            0
        }

        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: i32,
            success: i32,
            result: Option<&[u8]>,
        ) {
            self.runtime
                .handle_method_result(self.view_id, message_id, success != 0, result);
        }
    }
}

wrap_task! {
    struct CdpCallTimeoutTask {
        runtime: Arc<AutomationCdpRuntime>,
        cdp_id: i32,
    }

    impl Task {
        fn execute(&self) {
            self.runtime.handle_timeout(self.cdp_id);
        }
    }
}
