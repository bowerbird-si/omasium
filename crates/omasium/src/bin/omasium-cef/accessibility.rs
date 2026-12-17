//! Real CEF accessibility tree / location handler and reverse DOM action bridge.
//!
//! Upstream API gap documented for Phase 2.7:
//! Pinned CEF 158.0.7 (`CefBrowserHost`) and `cef` 158.1.1 expose one-way
//! accessibility notifications via `CefBrowserHost::SetAccessibilityState` and
//! `CefAccessibilityHandler::{OnAccessibilityTreeChange, OnAccessibilityLocationChange}`,
//! but provide **no** reverse `PerformAccessibilityAction` / `SendAccessibilityAction`
//! (`ui::AXActionData`) method.
//!
//! To prove real reverse interaction without fabricating clicks at assumed
//! coordinates, this module bridges validated `(document, tree_id, node_id)`
//! actions to the exact live DOM element over Chromium's in-process DevTools
//! protocol (`CefBrowserHost::SendDevToolsMessage` + `DevToolsMessageObserver`).
//! No remote debugging port is opened, and every async boundary re-checks the
//! active document and live AX tree before mutating DOM state.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use cef::*;
use omasium::Update;
use omasium::accessibility::{
    A11yAction, A11yActionOutcome, A11yActionRequest, A11yActionStatus, A11yDocumentState,
    A11yLocationChange, A11yNodeData, A11yNodeKey, A11yRect, A11yRole, A11yTreeDelta,
};

type ReportFn = Arc<dyn Fn(u64, Update) + Send + Sync>;

/// Per-browser accessibility bridge living on CEF's UI thread.
pub struct A11yBridge {
    report: ReportFn,
    state: Mutex<BridgeState>,
}

struct BridgeState {
    document_state: A11yDocumentState,
    enabled: bool,
    next_cdp_id: i32,
    pending: HashMap<i32, PendingCdp>,
}

enum PendingCdp {
    ResolveAxTree {
        request: A11yActionRequest,
    },
    Focus {
        request: A11yActionRequest,
    },
    ScrollIntoView {
        request: A11yActionRequest,
    },
    ResolveNodeForActivate {
        request: A11yActionRequest,
    },
    ResolveNodeForSetValue {
        request: A11yActionRequest,
        value: String,
    },
    CallFunction {
        request: A11yActionRequest,
        object_id: String,
    },
}

impl A11yBridge {
    pub fn new(report: ReportFn) -> Arc<Self> {
        Arc::new(Self {
            report,
            state: Mutex::new(BridgeState {
                document_state: A11yDocumentState::new(),
                enabled: false,
                next_cdp_id: 1,
                pending: HashMap::new(),
            }),
        })
    }

    pub fn handler(self: &Arc<Self>) -> AccessibilityHandler {
        CefA11yHandler::new(self.clone())
    }

    pub fn attach_observer(self: &Arc<Self>, host: &BrowserHost) -> Option<Registration> {
        let mut observer = CdpObserver::new(self.clone());
        host.add_dev_tools_message_observer(Some(&mut observer))
    }

    pub fn set_enabled(&self, host: &BrowserHost, enabled: bool) {
        {
            let mut state = self.state.lock().unwrap();
            state.enabled = enabled;
            if !enabled {
                let doc = state.document_state.document();
                state.document_state.reset_for_document(doc);
                state.pending.clear();
            }
        }
        host.set_accessibility_state(if enabled {
            State::ENABLED
        } else {
            State::DISABLED
        });
    }

    pub fn is_enabled(&self) -> bool {
        self.state.lock().unwrap().enabled
    }

    pub fn on_document_committed(&self, document: u64) {
        let stale: Vec<A11yActionRequest> = {
            let mut state = self.state.lock().unwrap();
            state.document_state.reset_for_document(document);
            state
                .pending
                .drain()
                .map(|(_, pending)| pending.into_request())
                .collect()
        };
        for request in stale {
            self.emit_outcome(
                document,
                request,
                A11yActionStatus::StaleDocument {
                    active_document: document,
                },
            );
        }
    }

    pub fn on_renderer_exited(&self) {
        let stale: Vec<A11yActionRequest> = {
            let mut state = self.state.lock().unwrap();
            state.document_state.clear();
            state
                .pending
                .drain()
                .map(|(_, pending)| pending.into_request())
                .collect()
        };
        for request in stale {
            self.emit_outcome(
                0,
                request,
                A11yActionStatus::StaleDocument { active_document: 0 },
            );
        }
    }

    /// Snapshot of the active document's accessibility state (used by internal tests/proofs).
    #[allow(dead_code)]
    pub fn snapshot(&self) -> A11yDocumentState {
        self.state.lock().unwrap().document_state.clone()
    }

    fn handle_tree_change(&self, value: &Value) {
        let deltas = parse_tree_change(value);
        if deltas.is_empty() {
            return;
        }
        let mut to_emit = Vec::new();
        {
            let mut state = self.state.lock().unwrap();
            let doc = state.document_state.document();
            if !state.enabled || doc == 0 {
                return;
            }
            for delta in deltas {
                if state.document_state.apply_tree_delta(doc, delta.clone()) {
                    to_emit.push((doc, delta));
                }
            }
        }
        for (doc, delta) in to_emit {
            (self.report)(doc, Update::A11yTree(delta));
        }
    }

    fn handle_location_change(&self, value: &Value) {
        let changes = parse_location_change(value);
        if changes.is_empty() {
            return;
        }
        let doc = {
            let mut state = self.state.lock().unwrap();
            let doc = state.document_state.document();
            if !state.enabled || doc == 0 {
                return;
            }
            if !state.document_state.apply_location_changes(doc, &changes) {
                return;
            }
            doc
        };
        (self.report)(doc, Update::A11yLocations(changes));
    }

    /// Validate and dispatch a reverse accessibility action against the live DOM.
    pub fn dispatch_action(&self, host: &BrowserHost, request: A11yActionRequest) {
        let (doc, node_dom_id, is_subframe) = {
            let state = self.state.lock().unwrap();
            let doc = state.document_state.document();
            match state.document_state.validate_action(&request.target) {
                Ok(node) => {
                    if node.ignored || node.disabled {
                        drop(state);
                        self.emit_outcome(
                            doc,
                            request,
                            A11yActionStatus::Unsupported(
                                "target node is disabled or ignored".into(),
                            ),
                        );
                        return;
                    }
                    if matches!(request.action, A11yAction::SetValue(_))
                        && !(node.editable || node.role.is_editable_role())
                    {
                        drop(state);
                        self.emit_outcome(
                            doc,
                            request,
                            A11yActionStatus::Unsupported(
                                "SetValue requires an editable form control".into(),
                            ),
                        );
                        return;
                    }
                    let is_subframe = state
                        .document_state
                        .main_tree_id()
                        .is_some_and(|main| main != request.target.tree_id);
                    (doc, node.dom_node_id, is_subframe)
                }
                Err(status) => {
                    drop(state);
                    self.emit_outcome(doc, request, status);
                    return;
                }
            }
        };

        if let Some(backend_node_id) = node_dom_id.filter(|&id| id > 0) {
            self.execute_with_backend_node_id(host, doc, request, backend_node_id);
            return;
        }

        if is_subframe {
            self.emit_outcome(
                doc,
                request,
                A11yActionStatus::Unsupported(
                    "subframe AX node lacked domNodeId; cross-frame CDP resolution is not yet supported"
                        .into(),
                ),
            );
            return;
        }

        // Fall back to CDP `Accessibility.getFullAXTree` to resolve Chromium's
        // `AXNodeId` -> `backendDOMNodeId` without guessing coordinates.
        self.send_cdp(
            host,
            "Accessibility.getFullAXTree",
            serde_json::json!({}),
            PendingCdp::ResolveAxTree { request },
        );
    }

    fn execute_with_backend_node_id(
        &self,
        host: &BrowserHost,
        doc: u64,
        request: A11yActionRequest,
        backend_node_id: i32,
    ) {
        if let Err(status) = self.revalidate(&request.target) {
            self.emit_outcome(doc, request, status);
            return;
        }
        match request.action.clone() {
            A11yAction::Focus => {
                // Best-effort scroll into view before native Blink focus.
                let _ = self.send_cdp_fire_and_forget(
                    host,
                    "DOM.scrollIntoViewIfNeeded",
                    serde_json::json!({ "backendNodeId": backend_node_id }),
                );
                self.send_cdp(
                    host,
                    "DOM.focus",
                    serde_json::json!({ "backendNodeId": backend_node_id }),
                    PendingCdp::Focus { request },
                );
            }
            A11yAction::ScrollIntoView => {
                self.send_cdp(
                    host,
                    "DOM.scrollIntoViewIfNeeded",
                    serde_json::json!({ "backendNodeId": backend_node_id }),
                    PendingCdp::ScrollIntoView { request },
                );
            }
            A11yAction::Activate => {
                self.send_cdp(
                    host,
                    "DOM.resolveNode",
                    serde_json::json!({ "backendNodeId": backend_node_id }),
                    PendingCdp::ResolveNodeForActivate { request },
                );
            }
            A11yAction::SetValue(value) => {
                self.send_cdp(
                    host,
                    "DOM.resolveNode",
                    serde_json::json!({ "backendNodeId": backend_node_id }),
                    PendingCdp::ResolveNodeForSetValue { request, value },
                );
            }
        }
    }

    fn revalidate(&self, target: &A11yNodeKey) -> Result<u64, A11yActionStatus> {
        let state = self.state.lock().unwrap();
        state.document_state.validate_action(target)?;
        Ok(state.document_state.document())
    }

    fn send_cdp(
        &self,
        host: &BrowserHost,
        method: &str,
        params: serde_json::Value,
        pending: PendingCdp,
    ) {
        let id = {
            let mut state = self.state.lock().unwrap();
            let id = state.next_cdp_id;
            state.next_cdp_id = state.next_cdp_id.wrapping_add(1).max(1);
            state.pending.insert(id, pending);
            id
        };
        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        let Ok(bytes) = serde_json::to_vec(&payload) else {
            return;
        };
        if host.send_dev_tools_message(Some(&bytes)) == 0 {
            let removed = self.state.lock().unwrap().pending.remove(&id);
            let doc = self.state.lock().unwrap().document_state.document();
            if let Some(pending) = removed {
                self.emit_outcome(
                    doc,
                    pending.into_request(),
                    A11yActionStatus::Failed(format!("CEF rejected CDP method {method}")),
                );
            }
        }
    }

    fn send_cdp_fire_and_forget(
        &self,
        host: &BrowserHost,
        method: &str,
        params: serde_json::Value,
    ) -> bool {
        let id = {
            let mut state = self.state.lock().unwrap();
            let id = state.next_cdp_id;
            state.next_cdp_id = state.next_cdp_id.wrapping_add(1).max(1);
            id
        };
        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        });
        serde_json::to_vec(&payload)
            .ok()
            .is_some_and(|bytes| host.send_dev_tools_message(Some(&bytes)) != 0)
    }

    fn handle_cdp_result(
        &self,
        browser: Option<&mut Browser>,
        message_id: i32,
        success: bool,
        result_bytes: Option<&[u8]>,
    ) {
        let Some(pending) = self.state.lock().unwrap().pending.remove(&message_id) else {
            return;
        };
        let doc = self.state.lock().unwrap().document_state.document();
        let parsed: serde_json::Value = result_bytes
            .and_then(|bytes| serde_json::from_slice(bytes).ok())
            .unwrap_or(serde_json::Value::Null);

        if !success {
            let err = parsed
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("CDP action failed")
                .to_owned();
            if let PendingCdp::CallFunction { ref object_id, .. } = pending
                && let Some(host) = browser.and_then(|b| b.host())
            {
                let _ = self.send_cdp_fire_and_forget(
                    &host,
                    "Runtime.releaseObject",
                    serde_json::json!({ "objectId": object_id }),
                );
            }
            let status = if err.contains("Could not find node")
                || err.contains("No node with given id")
                || err.contains("Cannot find context")
            {
                A11yActionStatus::StaleNode
            } else {
                A11yActionStatus::Failed(err)
            };
            self.emit_outcome(doc, pending.into_request(), status);
            return;
        }

        let host = browser.and_then(|b| b.host());

        match pending {
            PendingCdp::ResolveAxTree { request } => {
                if let Err(status) = self.revalidate(&request.target) {
                    self.emit_outcome(doc, request, status);
                    return;
                }
                let Some(host) = host else {
                    self.emit_outcome(
                        doc,
                        request,
                        A11yActionStatus::Failed("missing browser host".into()),
                    );
                    return;
                };
                let target_id_str = request.target.node_id.to_string();
                let backend_id = parsed
                    .get("nodes")
                    .and_then(|n| n.as_array())
                    .and_then(|nodes| {
                        nodes.iter().find_map(|node| {
                            let id_matches = node
                                .get("nodeId")
                                .and_then(|v| v.as_str())
                                .is_some_and(|s| s == target_id_str);
                            if id_matches {
                                node.get("backendDOMNodeId")
                                    .and_then(|v| v.as_i64())
                                    .and_then(|v| i32::try_from(v).ok())
                            } else {
                                None
                            }
                        })
                    });
                match backend_id {
                    Some(id) if id > 0 => {
                        self.execute_with_backend_node_id(&host, doc, request, id);
                    }
                    _ => {
                        self.emit_outcome(
                            doc,
                            request,
                            A11yActionStatus::Unsupported(
                                "accessibility node has no backing DOM node".into(),
                            ),
                        );
                    }
                }
            }
            PendingCdp::Focus { request } | PendingCdp::ScrollIntoView { request } => {
                match self.revalidate(&request.target) {
                    Ok(_) => self.emit_outcome(doc, request, A11yActionStatus::Applied),
                    Err(status) => self.emit_outcome(doc, request, status),
                }
            }
            PendingCdp::ResolveNodeForActivate { request } => {
                if let Err(status) = self.revalidate(&request.target) {
                    self.emit_outcome(doc, request, status);
                    return;
                }
                let Some(host) = host else {
                    self.emit_outcome(
                        doc,
                        request,
                        A11yActionStatus::Failed("missing browser host".into()),
                    );
                    return;
                };
                let Some(object_id) = parsed
                    .pointer("/object/objectId")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                else {
                    self.emit_outcome(doc, request, A11yActionStatus::StaleNode);
                    return;
                };
                const ACTIVATE_FN: &str = r#"function() {
                    if (!this || !this.isConnected) return { ok: false, status: 'stale' };
                    if (this.disabled) return { ok: false, status: 'unsupported', reason: 'control is disabled' };
                    if (typeof this.scrollIntoView === 'function') {
                        this.scrollIntoView({ block: 'nearest', inline: 'nearest' });
                    }
                    if (typeof this.focus === 'function') {
                        this.focus();
                    }
                    if (typeof this.click === 'function') {
                        this.click();
                        return { ok: true };
                    }
                    return { ok: false, status: 'unsupported', reason: 'element is not activatable' };
                }"#;
                self.send_cdp(
                    &host,
                    "Runtime.callFunctionOn",
                    serde_json::json!({
                        "objectId": object_id,
                        "functionDeclaration": ACTIVATE_FN,
                        "returnByValue": true,
                        "userGesture": true,
                    }),
                    PendingCdp::CallFunction { request, object_id },
                );
            }
            PendingCdp::ResolveNodeForSetValue { request, value } => {
                if let Err(status) = self.revalidate(&request.target) {
                    self.emit_outcome(doc, request, status);
                    return;
                }
                let Some(host) = host else {
                    self.emit_outcome(
                        doc,
                        request,
                        A11yActionStatus::Failed("missing browser host".into()),
                    );
                    return;
                };
                let Some(object_id) = parsed
                    .pointer("/object/objectId")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                else {
                    self.emit_outcome(doc, request, A11yActionStatus::StaleNode);
                    return;
                };
                const SET_VALUE_FN: &str = r#"function(nextValue) {
                    if (!this || !this.isConnected) return { ok: false, status: 'stale' };
                    if (this.disabled || this.readOnly) {
                        return { ok: false, status: 'unsupported', reason: 'control is disabled or read-only' };
                    }
                    if (typeof this.scrollIntoView === 'function') {
                        this.scrollIntoView({ block: 'nearest', inline: 'nearest' });
                    }
                    if (typeof this.focus === 'function') {
                        this.focus();
                    }
                    if (this instanceof HTMLInputElement) {
                        const desc = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value');
                        if (desc && desc.set) desc.set.call(this, nextValue); else this.value = nextValue;
                        this.dispatchEvent(new Event('input', { bubbles: true }));
                        this.dispatchEvent(new Event('change', { bubbles: true }));
                        return { ok: true };
                    }
                    if (this instanceof HTMLTextAreaElement) {
                        const desc = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value');
                        if (desc && desc.set) desc.set.call(this, nextValue); else this.value = nextValue;
                        this.dispatchEvent(new Event('input', { bubbles: true }));
                        this.dispatchEvent(new Event('change', { bubbles: true }));
                        return { ok: true };
                    }
                    if (this.isContentEditable) {
                        this.textContent = nextValue;
                        this.dispatchEvent(new Event('input', { bubbles: true }));
                        return { ok: true };
                    }
                    return { ok: false, status: 'unsupported', reason: 'element is not editable' };
                }"#;
                self.send_cdp(
                    &host,
                    "Runtime.callFunctionOn",
                    serde_json::json!({
                        "objectId": object_id,
                        "functionDeclaration": SET_VALUE_FN,
                        "arguments": [{ "value": value }],
                        "returnByValue": true,
                        "userGesture": true,
                    }),
                    PendingCdp::CallFunction { request, object_id },
                );
            }
            PendingCdp::CallFunction { request, object_id } => {
                if let Some(host) = host {
                    let _ = self.send_cdp_fire_and_forget(
                        &host,
                        "Runtime.releaseObject",
                        serde_json::json!({ "objectId": object_id }),
                    );
                }
                if parsed.get("exceptionDetails").is_some() {
                    let msg = parsed
                        .pointer("/exceptionDetails/text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("DOM action threw an exception")
                        .to_owned();
                    self.emit_outcome(doc, request, A11yActionStatus::Failed(msg));
                    return;
                }
                let val = parsed.pointer("/result/value");
                let ok = val
                    .and_then(|v| v.get("ok"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if ok {
                    self.emit_outcome(doc, request, A11yActionStatus::Applied);
                } else {
                    let status_tag = val
                        .and_then(|v| v.get("status"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("failed");
                    let reason = val
                        .and_then(|v| v.get("reason"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("DOM action did not succeed")
                        .to_owned();
                    let status = match status_tag {
                        "stale" => A11yActionStatus::StaleNode,
                        "unsupported" => A11yActionStatus::Unsupported(reason),
                        _ => A11yActionStatus::Failed(reason),
                    };
                    self.emit_outcome(doc, request, status);
                }
            }
        }
    }

    fn emit_outcome(&self, doc: u64, request: A11yActionRequest, status: A11yActionStatus) {
        (self.report)(
            doc,
            Update::A11yActionResult(A11yActionOutcome {
                request_id: request.request_id,
                target: request.target,
                status,
            }),
        );
    }
}

impl PendingCdp {
    fn into_request(self) -> A11yActionRequest {
        match self {
            Self::ResolveAxTree { request }
            | Self::Focus { request }
            | Self::ScrollIntoView { request }
            | Self::ResolveNodeForActivate { request }
            | Self::ResolveNodeForSetValue { request, .. }
            | Self::CallFunction { request, .. } => request,
        }
    }
}

wrap_accessibility_handler! {
    struct CefA11yHandler { bridge: Arc<A11yBridge> }

    impl AccessibilityHandler {
        fn on_accessibility_tree_change(&self, value: Option<&mut Value>) {
            if let Some(value) = value {
                self.bridge.handle_tree_change(value);
            }
        }

        fn on_accessibility_location_change(&self, value: Option<&mut Value>) {
            if let Some(value) = value {
                self.bridge.handle_location_change(value);
            }
        }
    }
}

wrap_dev_tools_message_observer! {
    struct CdpObserver { bridge: Arc<A11yBridge> }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            browser: Option<&mut Browser>,
            message_id: i32,
            success: i32,
            result: Option<&[u8]>,
        ) {
            self.bridge
                .handle_cdp_result(browser, message_id, success != 0, result);
        }
    }
}

// --- CEF CefValue parsing ---

fn dict_string(dict: &DictionaryValue, key: &str) -> Option<String> {
    let k = CefString::from(key);
    if dict.has_key(Some(&k)) == 0 {
        return None;
    }
    if dict.get_type(Some(&k)) != ValueType::STRING {
        return None;
    }
    let s = CefString::from(&dict.string(Some(&k))).to_string();
    Some(s)
}

fn dict_int(dict: &DictionaryValue, key: &str) -> Option<i32> {
    let k = CefString::from(key);
    if dict.has_key(Some(&k)) == 0 {
        return None;
    }
    match dict.get_type(Some(&k)) {
        ValueType::INT => Some(dict.int(Some(&k))),
        ValueType::DOUBLE => Some(dict.double(Some(&k)) as i32),
        ValueType::STRING => CefString::from(&dict.string(Some(&k)))
            .to_string()
            .parse::<i32>()
            .ok(),
        _ => None,
    }
}

fn dict_f32(dict: &DictionaryValue, key: &str) -> Option<f32> {
    let k = CefString::from(key);
    if dict.has_key(Some(&k)) == 0 {
        return None;
    }
    match dict.get_type(Some(&k)) {
        ValueType::DOUBLE => Some(dict.double(Some(&k)) as f32),
        ValueType::INT => Some(dict.int(Some(&k)) as f32),
        ValueType::STRING => CefString::from(&dict.string(Some(&k)))
            .to_string()
            .parse::<f32>()
            .ok(),
        _ => None,
    }
}

fn dict_bool(dict: &DictionaryValue, key: &str) -> Option<bool> {
    let k = CefString::from(key);
    if dict.has_key(Some(&k)) == 0 {
        return None;
    }
    match dict.get_type(Some(&k)) {
        ValueType::BOOL => Some(dict.bool(Some(&k)) != 0),
        ValueType::INT => Some(dict.int(Some(&k)) != 0),
        _ => None,
    }
}

fn dict_dict(dict: &DictionaryValue, key: &str) -> Option<DictionaryValue> {
    let k = CefString::from(key);
    if dict.has_key(Some(&k)) == 0 || dict.get_type(Some(&k)) != ValueType::DICTIONARY {
        return None;
    }
    dict.dictionary(Some(&k))
}

fn dict_list(dict: &DictionaryValue, key: &str) -> Option<ListValue> {
    let k = CefString::from(key);
    if dict.has_key(Some(&k)) == 0 || dict.get_type(Some(&k)) != ValueType::LIST {
        return None;
    }
    dict.list(Some(&k))
}

fn parse_rect(dict: &DictionaryValue) -> A11yRect {
    A11yRect {
        x: dict_f32(dict, "x").unwrap_or(0.0),
        y: dict_f32(dict, "y").unwrap_or(0.0),
        width: dict_f32(dict, "width").unwrap_or(0.0),
        height: dict_f32(dict, "height").unwrap_or(0.0),
    }
}

fn parse_transform(list: &ListValue) -> Option<[f32; 16]> {
    if list.size() != 16 {
        return None;
    }
    let mut matrix = [0.0f32; 16];
    for (idx, slot) in matrix.iter_mut().enumerate() {
        *slot = match list.get_type(idx) {
            ValueType::DOUBLE => list.double(idx) as f32,
            ValueType::INT => list.int(idx) as f32,
            _ => return None,
        };
    }
    Some(matrix)
}

fn parse_states(dict: &DictionaryValue) -> HashMap<String, bool> {
    let mut out = HashMap::new();
    for key_name in ["state", "states"] {
        let k = CefString::from(key_name);
        if dict.has_key(Some(&k)) == 0 {
            continue;
        }
        match dict.get_type(Some(&k)) {
            ValueType::DICTIONARY => {
                if let Some(states) = dict.dictionary(Some(&k)) {
                    let mut keys = CefStringList::new();
                    states.keys(Some(&mut keys));
                    for key in keys {
                        if let Some(val) = dict_bool(&states, &key) {
                            out.insert(key.to_ascii_lowercase(), val);
                        }
                    }
                }
            }
            ValueType::LIST => {
                if let Some(states) = dict.list(Some(&k)) {
                    for idx in 0..states.size() {
                        if states.get_type(idx) == ValueType::STRING {
                            let name = CefString::from(&states.string(idx)).to_string();
                            out.insert(name.to_ascii_lowercase(), true);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_node(dict: &DictionaryValue) -> Option<A11yNodeData> {
    let id = dict_int(dict, "id")?;
    let states = parse_states(dict);
    let state_true = |name: &str| states.get(name).copied().unwrap_or(false);

    let multiline = state_true("multiline");
    let raw_role = dict_string(dict, "role").unwrap_or_else(|| "unknown".into());
    let role = A11yRole::from_cef_role(&raw_role, multiline);

    let bounds = dict_dict(dict, "location")
        .or_else(|| dict_dict(dict, "bounds"))
        .map(|d| parse_rect(&d))
        .unwrap_or_default();

    let offset_container_id = dict_int(dict, "offset_container_id")
        .or_else(|| dict_int(dict, "offsetContainerId"))
        .filter(|&cid| cid >= 0);

    let transform = dict_list(dict, "transform").and_then(|l| parse_transform(&l));

    let mut child_ids = Vec::new();
    if let Some(children) = dict_list(dict, "child_ids").or_else(|| dict_list(dict, "childIds")) {
        for idx in 0..children.size() {
            if children.get_type(idx) == ValueType::INT {
                child_ids.push(children.int(idx));
            }
        }
    }

    let attrs = dict_dict(dict, "attributes");
    let attr_str = |a: &Option<DictionaryValue>, key: &str, alt: &str| {
        a.as_ref()
            .and_then(|d| dict_string(d, key).or_else(|| dict_string(d, alt)))
    };
    let attr_int = |a: &Option<DictionaryValue>, key: &str, alt: &str| {
        a.as_ref()
            .and_then(|d| dict_int(d, key).or_else(|| dict_int(d, alt)))
    };
    let attr_f32 = |a: &Option<DictionaryValue>, key: &str, alt: &str| {
        a.as_ref()
            .and_then(|d| dict_f32(d, key).or_else(|| dict_f32(d, alt)))
    };

    let name = attr_str(&attrs, "name", "Name").filter(|s| !s.is_empty());
    let value = attr_str(&attrs, "value", "Value");
    let description = attr_str(&attrs, "description", "Description").filter(|s| !s.is_empty());
    let placeholder = attr_str(&attrs, "placeholder", "Placeholder").filter(|s| !s.is_empty());
    let url = attr_str(&attrs, "url", "Url").filter(|s| !s.is_empty());
    let html_tag = attr_str(&attrs, "htmlTag", "html_tag").filter(|s| !s.is_empty());
    let child_tree_id = attr_str(&attrs, "childTreeId", "child_tree_id").filter(|s| !s.is_empty());
    let live = attr_str(&attrs, "live", "containerLiveStatus").filter(|s| !s.is_empty());
    let dom_node_id = attr_int(&attrs, "domNodeId", "dom_node_id").filter(|&id| id > 0);
    let heading_level = attr_int(&attrs, "hierarchicalLevel", "hierarchical_level")
        .and_then(|lvl| u32::try_from(lvl).ok())
        .filter(|&lvl| lvl > 0);
    let scroll_x = attr_f32(&attrs, "scrollX", "scroll_x").unwrap_or(0.0);
    let scroll_y = attr_f32(&attrs, "scrollY", "scroll_y").unwrap_or(0.0);

    let restriction_disabled = attr_str(&attrs, "restriction", "Restriction")
        .is_some_and(|r| r.eq_ignore_ascii_case("disabled"));
    let checked = attr_str(&attrs, "checkedState", "checked_state").and_then(|c| {
        match c.to_ascii_lowercase().as_str() {
            "true" | "2" => Some(true),
            "false" | "1" => Some(false),
            _ => None,
        }
    });

    Some(A11yNodeData {
        id,
        role,
        name,
        value,
        description,
        placeholder,
        url,
        html_tag,
        dom_node_id,
        child_ids,
        child_tree_id,
        offset_container_id,
        bounds,
        transform,
        scroll_x,
        scroll_y,
        focusable: state_true("focusable"),
        editable: state_true("editable"),
        multiline,
        disabled: state_true("disabled") || restriction_disabled,
        required: state_true("required"),
        offscreen: state_true("offscreen"),
        ignored: state_true("ignored"),
        checked,
        heading_level,
        live,
    })
}

pub fn parse_tree_change(value: &Value) -> Vec<A11yTreeDelta> {
    if value.get_type() != ValueType::DICTIONARY {
        return Vec::new();
    }
    let Some(root) = value.dictionary() else {
        return Vec::new();
    };
    let top_tree_id = dict_string(&root, "ax_tree_id").unwrap_or_default();
    let Some(updates) = dict_list(&root, "updates") else {
        return Vec::new();
    };

    let mut deltas = Vec::with_capacity(updates.size());
    for idx in 0..updates.size() {
        let Some(upd) = updates.dictionary(idx) else {
            continue;
        };
        let has_tree_data = dict_bool(&upd, "has_tree_data").unwrap_or(false);
        let tree_data = dict_dict(&upd, "tree_data");

        let tree_id = tree_data
            .as_ref()
            .and_then(|td| dict_string(td, "tree_id"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| top_tree_id.clone());
        if tree_id.is_empty() {
            continue;
        }

        let parent_tree_id = tree_data
            .as_ref()
            .and_then(|td| dict_string(td, "parent_tree_id"))
            .filter(|s| !s.is_empty());
        let focused_tree_id = tree_data
            .as_ref()
            .and_then(|td| dict_string(td, "focused_tree_id"))
            .filter(|s| !s.is_empty());
        let focus_id = tree_data
            .as_ref()
            .and_then(|td| dict_int(td, "focus_id"))
            .filter(|&id| id > 0);
        let title = tree_data
            .as_ref()
            .and_then(|td| dict_string(td, "title"))
            .filter(|s| !s.is_empty());
        let url = tree_data
            .as_ref()
            .and_then(|td| dict_string(td, "url"))
            .filter(|s| !s.is_empty());

        let root_id = dict_int(&upd, "root_id").filter(|&id| id > 0);
        let node_id_to_clear = dict_int(&upd, "node_id_to_clear").filter(|&id| id > 0);

        let mut nodes = Vec::new();
        if let Some(node_list) = dict_list(&upd, "nodes") {
            nodes.reserve(node_list.size());
            for nidx in 0..node_list.size() {
                if let Some(ndict) = node_list.dictionary(nidx)
                    && let Some(node) = parse_node(&ndict)
                {
                    nodes.push(node);
                }
            }
        }

        deltas.push(A11yTreeDelta {
            tree_id,
            parent_tree_id,
            focused_tree_id,
            root_id,
            focus_id,
            node_id_to_clear,
            has_tree_data,
            title,
            url,
            nodes,
        });
    }
    deltas
}

pub fn parse_location_change(value: &Value) -> Vec<A11yLocationChange> {
    let list = match value.get_type() {
        ValueType::LIST => value.list(),
        ValueType::DICTIONARY => value.dictionary().and_then(|d| dict_list(&d, "changes")),
        _ => None,
    };
    let Some(list) = list else {
        return Vec::new();
    };
    let mut changes = Vec::with_capacity(list.size());
    for idx in 0..list.size() {
        let Some(item) = list.dictionary(idx) else {
            continue;
        };
        let Some(tree_id) = dict_string(&item, "ax_tree_id").filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(node_id) = dict_int(&item, "id") else {
            continue;
        };
        let Some(loc) = dict_dict(&item, "new_location") else {
            continue;
        };
        let bounds = dict_dict(&loc, "bounds")
            .or_else(|| dict_dict(&loc, "location"))
            .map(|b| parse_rect(&b))
            .unwrap_or_default();
        let offset_container_id = dict_int(&loc, "offset_container_id").filter(|&cid| cid >= 0);
        let transform = dict_list(&loc, "transform").and_then(|l| parse_transform(&l));
        changes.push(A11yLocationChange {
            tree_id,
            node_id,
            offset_container_id,
            bounds,
            transform,
        });
    }
    changes
}
