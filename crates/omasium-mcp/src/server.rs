//! Pure-Rust MCP stdio JSON-RPC 2.0 server backed strictly by `omasium-broker`
//! and the canonical `omasium-protocol` [`ActionCatalog`] (`docs/cli.md`, `BWB-1620`–`BWB-1622`).

use crate::catalog::{
    build_action_request_from_tool_call, catalog_resource_payload, list_tools_for_session,
};
use crate::protocol::{
    CallToolParams, CancelledParams, ERR_INTERNAL_ERROR, ERR_INVALID_PARAMS, ERR_INVALID_REQUEST,
    ERR_METHOD_NOT_FOUND, ERR_PARSE_ERROR, ERR_RESOURCE_NOT_FOUND, ERR_SERVER_NOT_INITIALIZED,
    ERR_SESSION_TERMINATED, FrameReadError, InitializeParams, InitializeResult, JsonRpcId,
    JsonRpcIncoming, JsonRpcRequest, JsonRpcResponse, ListResourcesResult, ListToolsResult,
    McpResource, RESOURCE_URI_CATALOG_ACTIONS, RESOURCE_URI_SESSION_CAPABILITIES,
    ReadResourceParams, ReadResourceResult, ResourceContent, ResourcesCapability, SERVER_NAME,
    SERVER_VERSION, ServerCapabilities, ServerInfo, ToolsCapability,
    action_response_to_tool_result, negotiate_protocol_version, parse_incoming_line,
    read_frame_line,
};
use crate::session::{
    ActiveRequestKind, BrokerTransport, CancelToken, RegisterOutcome, SessionGate, SessionHandle,
    SessionTerminationReason, SharedOutputBuffer, detect_terminal_revocation,
};
use omasium_broker::{BrokerError, CallerSummary};
use omasium_protocol::{
    ActionCatalog, ActionId, ActionRequest, ActionResponse, ActionStatus, CapabilitiesReport,
    SessionCapabilities,
};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Reason an [`McpServer`] stdio session exited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionExit {
    /// Clean EOF on the input stream.
    Eof,
    /// Session was terminated due to human takeover, broker revocation, or disconnect.
    Terminated(SessionTerminationReason),
}

enum WorkItem {
    ListTools {
        id: JsonRpcId,
        cancel: CancelToken,
    },
    CallTool {
        id: JsonRpcId,
        request: Box<ActionRequest>,
        cancel: CancelToken,
        done: CancelToken,
    },
    ListResources {
        id: JsonRpcId,
        cancel: CancelToken,
    },
    ReadResource {
        id: JsonRpcId,
        uri: String,
        cancel: CancelToken,
    },
}

/// Optional external MCP stdio adapter server bound to ONE authenticated broker session.
///
/// Guarantees:
/// - Dispatches every tool call and capability query strictly through `omasium-broker`.
/// - Never writes diagnostics to stdout (diagnostics go strictly to `stderr`).
/// - Never replays actions or recovers expired/revoked authority across restarts.
/// - Handles mid-flight `notifications/cancelled` and out-of-band human takeover /
///   session revocation cleanly, dropping late results and sealing stdout.
pub struct McpServer {
    transport: Arc<dyn BrokerTransport>,
    catalog: &'static ActionCatalog,
    gate: Arc<SessionGate>,
    initialized: AtomicBool,
    client_initialized_notified: AtomicBool,
    req_seq: AtomicU64,
}

impl McpServer {
    /// Create a new [`McpServer`] bound to `transport` and the standard [`ActionCatalog`].
    #[must_use]
    pub fn new<T: BrokerTransport>(transport: T) -> Self {
        Self::with_shared_transport(Arc::new(transport))
    }

    /// Create a new [`McpServer`] wrapping a shared [`BrokerTransport`] handle.
    #[must_use]
    pub fn with_shared_transport(transport: Arc<dyn BrokerTransport>) -> Self {
        Self {
            transport,
            catalog: ActionCatalog::standard(),
            gate: Arc::new(SessionGate::new()),
            initialized: AtomicBool::new(false),
            client_initialized_notified: AtomicBool::new(false),
            req_seq: AtomicU64::new(1),
        }
    }

    /// Return a cloneable [`SessionHandle`] for inspecting metrics or triggering
    /// human takeover / revocation on THIS session only.
    #[must_use]
    pub fn handle(&self) -> SessionHandle {
        SessionHandle::new(
            self.transport.caller().clone(),
            Arc::clone(&self.gate),
            Arc::clone(&self.transport),
        )
    }

    /// Return the non-secret caller summary bound to this session.
    #[must_use]
    pub fn caller(&self) -> &CallerSummary {
        self.transport.caller()
    }

    /// Whether `initialize` has completed on this session.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::SeqCst)
    }

    /// Whether `notifications/initialized` was received from the client.
    #[must_use]
    pub fn client_notified_initialized(&self) -> bool {
        self.client_initialized_notified.load(Ordering::SeqCst)
    }

    fn next_request_id(&self, prefix: &str, jsonrpc_id: &JsonRpcId) -> String {
        let seq = self.req_seq.fetch_add(1, Ordering::Relaxed);
        format!("mcp-{prefix}-{jsonrpc_id}-{seq}")
    }

    /// Run the MCP JSON-RPC 2.0 stdio loop over `reader` and `writer`, sending all
    /// diagnostics strictly to `stderr`.
    ///
    /// Takes ownership of `writer` so that human takeover or session revocation can
    /// immediately drop the output stream and guarantee zero further output.
    pub fn run_io<R, W, E>(
        &self,
        mut reader: R,
        writer: W,
        stderr: &mut E,
    ) -> io::Result<SessionExit>
    where
        R: BufRead,
        W: Write + Send + 'static,
        E: Write,
    {
        if !self.gate.attach_writer(Box::new(writer)) {
            let reason = self.gate.termination_reason().unwrap_or_else(|| {
                SessionTerminationReason::TransportDisconnected {
                    reason: "session was already terminated".to_owned(),
                }
            });
            return Ok(SessionExit::Terminated(reason));
        }

        let (work_tx, work_rx) = mpsc::channel::<WorkItem>();
        let worker_transport = Arc::clone(&self.transport);
        let worker_gate = Arc::clone(&self.gate);
        let worker_catalog = self.catalog;

        let worker_handle = thread::Builder::new()
            .name(format!("omasium-mcp-worker-{}", self.transport.caller().id))
            .spawn(move || {
                run_dispatch_worker(work_rx, worker_transport, worker_gate, worker_catalog);
            })?;

        loop {
            if self.gate.is_terminated() {
                break;
            }

            let line = match read_frame_line(&mut reader) {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(FrameReadError::FrameTooLarge { max }) => {
                    let _ = writeln!(stderr, "omasium-mcp: incoming frame exceeded {max} bytes");
                    let resp = JsonRpcResponse::err(
                        None,
                        ERR_INVALID_REQUEST,
                        format!("JSON-RPC frame exceeds maximum allowed size ({max} bytes)"),
                        None,
                    );
                    self.gate.send_control_response(&resp);
                    continue;
                }
                Err(FrameReadError::InvalidUtf8(err)) => {
                    let _ = writeln!(stderr, "omasium-mcp: invalid UTF-8 input: {err}");
                    let resp = JsonRpcResponse::err(
                        None,
                        ERR_PARSE_ERROR,
                        "incoming frame is not valid UTF-8",
                        None,
                    );
                    self.gate.send_control_response(&resp);
                    continue;
                }
                Err(FrameReadError::Io(err)) => {
                    let _ = writeln!(stderr, "omasium-mcp: stdin read error: {err}");
                    break;
                }
            };

            if line.trim().is_empty() {
                continue;
            }

            // Re-check immediately after read unblocks so post-takeover input is never dispatched.
            if self.gate.is_terminated() {
                self.gate.record_suppressed_request();
                break;
            }

            match parse_incoming_line(&line) {
                Err(err_resp) => {
                    self.gate.send_control_response(&err_resp);
                }
                Ok(JsonRpcIncoming::Notification(notif)) => {
                    self.handle_notification(&notif.method, notif.params, stderr);
                }
                Ok(JsonRpcIncoming::Request(req)) => {
                    self.handle_request(req, &work_tx, stderr);
                }
            }
        }

        // Closing the channel lets the worker finish FIFO queued items on clean EOF,
        // or exit immediately when all items were cancelled by takeover/revocation.
        drop(work_tx);
        let _ = worker_handle.join();
        self.gate.detach_writer();

        match self.gate.termination_reason() {
            Some(reason) => Ok(SessionExit::Terminated(reason)),
            None => Ok(SessionExit::Eof),
        }
    }

    /// Convenience wrapper for synchronous/in-memory tests with non-`'static` writers
    /// such as `&mut Vec<u8>`.
    pub fn run_buffered<R, W, E>(
        &self,
        reader: R,
        writer: &mut W,
        stderr: &mut E,
    ) -> io::Result<SessionExit>
    where
        R: BufRead,
        W: Write,
        E: Write,
    {
        let buf = SharedOutputBuffer::new();
        let exit = self.run_io(reader, buf.clone(), stderr)?;
        let bytes = buf.snapshot();
        if !bytes.is_empty() {
            writer.write_all(&bytes)?;
            writer.flush()?;
        }
        Ok(exit)
    }

    fn handle_notification<E: Write>(&self, method: &str, params: Option<Value>, stderr: &mut E) {
        match method {
            "notifications/initialized" => {
                self.client_initialized_notified
                    .store(true, Ordering::SeqCst);
            }
            "notifications/cancelled" => {
                let Some(raw) = params else {
                    let _ = writeln!(
                        stderr,
                        "omasium-mcp: ignoring notifications/cancelled without params"
                    );
                    return;
                };
                match serde_json::from_value::<CancelledParams>(raw) {
                    Ok(cancelled) => {
                        let reason = cancelled
                            .reason
                            .as_deref()
                            .unwrap_or("cancelled by MCP client");
                        if let Some(action_req_id) =
                            self.gate.cancel_request(&cancelled.request_id, reason)
                        {
                            self.transport.cancel_request(&action_req_id);
                        }
                    }
                    Err(err) => {
                        let _ = writeln!(
                            stderr,
                            "omasium-mcp: malformed notifications/cancelled params: {err}"
                        );
                    }
                }
            }
            _ => {
                // Per JSON-RPC 2.0, unknown notifications are silently ignored without response.
            }
        }
    }

    fn handle_request<E: Write>(
        &self,
        req: JsonRpcRequest,
        work_tx: &mpsc::Sender<WorkItem>,
        stderr: &mut E,
    ) {
        match req.method.as_str() {
            "initialize" => {
                let params: InitializeParams = match req.params {
                    None | Some(Value::Null) => InitializeParams::default(),
                    Some(v) => match serde_json::from_value(v) {
                        Ok(p) => p,
                        Err(err) => {
                            let resp = JsonRpcResponse::err(
                                Some(req.id),
                                ERR_INVALID_PARAMS,
                                format!("invalid initialize params: {err}"),
                                None,
                            );
                            self.gate.send_control_response(&resp);
                            return;
                        }
                    },
                };

                let negotiated = negotiate_protocol_version(params.protocol_version.as_deref());
                self.initialized.store(true, Ordering::SeqCst);

                let init_result = InitializeResult {
                    protocol_version: negotiated.to_owned(),
                    capabilities: ServerCapabilities {
                        tools: ToolsCapability {
                            list_changed: false,
                        },
                        resources: ResourcesCapability {},
                    },
                    server_info: ServerInfo {
                        name: SERVER_NAME.to_owned(),
                        version: SERVER_VERSION.to_owned(),
                    },
                    instructions: Some(
                        "Omasium external MCP stdio adapter over the canonical ActionCatalog and omasium-broker authority boundary. Every tool call is validated per request by the broker."
                            .to_owned(),
                    ),
                };

                let resp = JsonRpcResponse::ok(
                    req.id,
                    serde_json::to_value(init_result).expect("InitializeResult serializes"),
                );
                self.gate.send_control_response(&resp);
            }
            "ping" => {
                let resp = JsonRpcResponse::ok(req.id, json!({}));
                self.gate.send_control_response(&resp);
            }
            "tools/list" => {
                if !self.require_initialized(&req.id) {
                    return;
                }
                let action_req_id = self.next_request_id("tools-list", &req.id);
                let Some((cancel, _done)) =
                    self.register_or_reject(&req.id, action_req_id, ActiveRequestKind::Other)
                else {
                    return;
                };
                if work_tx
                    .send(WorkItem::ListTools { id: req.id, cancel })
                    .is_err()
                {
                    let _ = writeln!(stderr, "omasium-mcp: dispatch worker channel closed");
                }
            }
            "tools/call" => {
                if !self.require_initialized(&req.id) {
                    return;
                }
                let call_params: CallToolParams = match req.params {
                    Some(v) => match serde_json::from_value(v) {
                        Ok(p) => p,
                        Err(err) => {
                            let resp = JsonRpcResponse::err(
                                Some(req.id),
                                ERR_INVALID_PARAMS,
                                format!("invalid tools/call params: {err}"),
                                None,
                            );
                            self.gate.send_control_response(&resp);
                            return;
                        }
                    },
                    None => {
                        let resp = JsonRpcResponse::err(
                            Some(req.id),
                            ERR_INVALID_PARAMS,
                            "tools/call requires params object with 'name'",
                            None,
                        );
                        self.gate.send_control_response(&resp);
                        return;
                    }
                };

                let default_req_id = self.next_request_id("call", &req.id);
                let action_req = match build_action_request_from_tool_call(
                    &call_params.name,
                    call_params.arguments,
                    default_req_id,
                    self.catalog,
                ) {
                    Ok(r) => r,
                    Err(err) => {
                        let resp = JsonRpcResponse::err(
                            Some(req.id),
                            ERR_INVALID_PARAMS,
                            err.to_string(),
                            None,
                        );
                        self.gate.send_control_response(&resp);
                        return;
                    }
                };

                let Some((cancel, done)) = self.register_or_reject(
                    &req.id,
                    action_req.request_id.clone(),
                    ActiveRequestKind::ToolCall {
                        action_name: action_req.action.as_str().to_owned(),
                    },
                ) else {
                    return;
                };

                if work_tx
                    .send(WorkItem::CallTool {
                        id: req.id,
                        request: Box::new(action_req),
                        cancel,
                        done,
                    })
                    .is_err()
                {
                    let _ = writeln!(stderr, "omasium-mcp: dispatch worker channel closed");
                }
            }
            "resources/list" => {
                if !self.require_initialized(&req.id) {
                    return;
                }
                let action_req_id = self.next_request_id("res-list", &req.id);
                let Some((cancel, _done)) =
                    self.register_or_reject(&req.id, action_req_id, ActiveRequestKind::Other)
                else {
                    return;
                };
                if work_tx
                    .send(WorkItem::ListResources { id: req.id, cancel })
                    .is_err()
                {
                    let _ = writeln!(stderr, "omasium-mcp: dispatch worker channel closed");
                }
            }
            "resources/read" => {
                if !self.require_initialized(&req.id) {
                    return;
                }
                let read_params: ReadResourceParams = match req.params {
                    Some(v) => match serde_json::from_value(v) {
                        Ok(p) => p,
                        Err(err) => {
                            let resp = JsonRpcResponse::err(
                                Some(req.id),
                                ERR_INVALID_PARAMS,
                                format!("invalid resources/read params: {err}"),
                                None,
                            );
                            self.gate.send_control_response(&resp);
                            return;
                        }
                    },
                    None => {
                        let resp = JsonRpcResponse::err(
                            Some(req.id),
                            ERR_INVALID_PARAMS,
                            "resources/read requires params object with 'uri'",
                            None,
                        );
                        self.gate.send_control_response(&resp);
                        return;
                    }
                };

                let action_req_id = self.next_request_id("res-read", &req.id);
                let Some((cancel, _done)) =
                    self.register_or_reject(&req.id, action_req_id, ActiveRequestKind::Other)
                else {
                    return;
                };
                if work_tx
                    .send(WorkItem::ReadResource {
                        id: req.id,
                        uri: read_params.uri,
                        cancel,
                    })
                    .is_err()
                {
                    let _ = writeln!(stderr, "omasium-mcp: dispatch worker channel closed");
                }
            }
            other => {
                let resp = JsonRpcResponse::err(
                    Some(req.id),
                    ERR_METHOD_NOT_FOUND,
                    format!("method not found: '{other}'"),
                    None,
                );
                self.gate.send_control_response(&resp);
            }
        }
    }

    fn require_initialized(&self, id: &JsonRpcId) -> bool {
        if self.initialized.load(Ordering::SeqCst) {
            return true;
        }
        let resp = JsonRpcResponse::err(
            Some(id.clone()),
            ERR_SERVER_NOT_INITIALIZED,
            "MCP session not initialized: call 'initialize' first",
            None,
        );
        self.gate.send_control_response(&resp);
        false
    }

    fn register_or_reject(
        &self,
        id: &JsonRpcId,
        action_request_id: String,
        kind: ActiveRequestKind,
    ) -> Option<(CancelToken, CancelToken)> {
        match self
            .gate
            .register_request(id.clone(), action_request_id, kind)
        {
            RegisterOutcome::Registered { cancel, done } => Some((cancel, done)),
            RegisterOutcome::Terminated => None,
            RegisterOutcome::DuplicateId => {
                let resp = JsonRpcResponse::err(
                    Some(id.clone()),
                    ERR_INVALID_REQUEST,
                    format!("request id '{id}' is already active in-flight"),
                    None,
                );
                self.gate.send_control_response(&resp);
                None
            }
        }
    }
}

fn run_dispatch_worker(
    work_rx: mpsc::Receiver<WorkItem>,
    transport: Arc<dyn BrokerTransport>,
    gate: Arc<SessionGate>,
    catalog: &'static ActionCatalog,
) {
    while let Ok(item) = work_rx.recv() {
        match item {
            WorkItem::ListTools { id, cancel } => {
                if cancel.is_cancelled() || gate.is_terminated() {
                    continue;
                }
                let (resp, terminal) = match fetch_live_capabilities(&*transport, &id, &cancel) {
                    Ok(report) => {
                        let tools = list_tools_for_session(
                            catalog,
                            transport.caller(),
                            Some(&report.session),
                        );
                        let payload = ListToolsResult { tools };
                        (
                            JsonRpcResponse::ok(
                                id.clone(),
                                serde_json::to_value(payload).expect("ListToolsResult serializes"),
                            ),
                            None,
                        )
                    }
                    Err(err_box) => *err_box,
                };
                finish_worker_item(&gate, &transport, &id, &resp, terminal);
            }
            WorkItem::CallTool {
                id,
                request,
                cancel,
                done,
            } => {
                if cancel.is_cancelled() || gate.is_terminated() {
                    continue;
                }

                // Arm cooperative per-request deadline watcher when `timeout_ms` is specified.
                let timeout_watcher = request.timeout_ms.map(|ms| {
                    let watch_gate = Arc::clone(&gate);
                    let watch_transport = Arc::clone(&transport);
                    let watch_done = done.clone();
                    let watch_id = id.clone();
                    let watch_req = request.clone();
                    thread::Builder::new()
                        .name("omasium-mcp-deadline".into())
                        .spawn(move || {
                            if !watch_done.wait_cancelled_timeout(Duration::from_millis(ms)) {
                                let timeout_action_resp = ActionResponse::err(
                                    &watch_req,
                                    ActionStatus::Timeout,
                                    "request_timeout",
                                    format!(
                                        "action '{}' exceeded deadline of {ms} ms",
                                        watch_req.action
                                    ),
                                );
                                let tool_res = action_response_to_tool_result(&timeout_action_resp);
                                let rpc_resp = JsonRpcResponse::ok(
                                    watch_id.clone(),
                                    serde_json::to_value(tool_res)
                                        .expect("CallToolResult serializes"),
                                );
                                if let Some(action_req_id) =
                                    watch_gate.timeout_request(&watch_id, &rpc_resp)
                                {
                                    watch_transport.cancel_request(&action_req_id);
                                }
                            }
                        })
                        .ok()
                });

                let (resp, terminal) = match transport.dispatch(&request, &cancel) {
                    Ok(action_resp) => {
                        let terminal = detect_terminal_revocation(&action_resp);
                        let tool_res = action_response_to_tool_result(&action_resp);
                        (
                            JsonRpcResponse::ok(
                                id.clone(),
                                serde_json::to_value(tool_res).expect("CallToolResult serializes"),
                            ),
                            terminal,
                        )
                    }
                    Err(err) => {
                        let (status, code, terminal) = classify_broker_error(&err);
                        let action_resp =
                            ActionResponse::err(&request, status, code, err.to_string());
                        let tool_res = action_response_to_tool_result(&action_resp);
                        (
                            JsonRpcResponse::ok(
                                id.clone(),
                                serde_json::to_value(tool_res).expect("CallToolResult serializes"),
                            ),
                            terminal,
                        )
                    }
                };

                finish_worker_item(&gate, &transport, &id, &resp, terminal);
                done.cancel("worker_finished");
                if let Some(Some(handle)) = timeout_watcher {
                    let _ = handle.join();
                }
            }
            WorkItem::ListResources { id, cancel } => {
                if cancel.is_cancelled() || gate.is_terminated() {
                    continue;
                }
                let result = ListResourcesResult {
                    resources: vec![
                        McpResource {
                            uri: RESOURCE_URI_CATALOG_ACTIONS.to_owned(),
                            name: "Omasium Action Catalog".to_owned(),
                            description: Some(
                                "Public Omasium action definitions scoped with this session's authority visibility"
                                    .to_owned(),
                            ),
                            mime_type: Some("application/json".to_owned()),
                        },
                        McpResource {
                            uri: RESOURCE_URI_SESSION_CAPABILITIES.to_owned(),
                            name: "Omasium Session Capabilities".to_owned(),
                            description: Some(
                                "Engine support reported separately from this session's broker authority and active grants"
                                    .to_owned(),
                            ),
                            mime_type: Some("application/json".to_owned()),
                        },
                    ],
                };
                let resp = JsonRpcResponse::ok(
                    id.clone(),
                    serde_json::to_value(result).expect("ListResourcesResult serializes"),
                );
                finish_worker_item(&gate, &transport, &id, &resp, None);
            }
            WorkItem::ReadResource { id, uri, cancel } => {
                if cancel.is_cancelled() || gate.is_terminated() {
                    continue;
                }
                let (resp, terminal) = match uri.as_str() {
                    RESOURCE_URI_CATALOG_ACTIONS => {
                        match fetch_live_capabilities(&*transport, &id, &cancel) {
                            Ok(report) => {
                                let payload = catalog_resource_payload(
                                    catalog,
                                    transport.caller(),
                                    Some(&report.session),
                                );
                                let text = serde_json::to_string(&payload)
                                    .unwrap_or_else(|_| "{}".to_owned());
                                let res = ReadResourceResult {
                                    contents: vec![ResourceContent {
                                        uri,
                                        mime_type: Some("application/json".to_owned()),
                                        text,
                                    }],
                                };
                                (
                                    JsonRpcResponse::ok(
                                        id.clone(),
                                        serde_json::to_value(res)
                                            .expect("ReadResourceResult serializes"),
                                    ),
                                    None,
                                )
                            }
                            Err(err_box) => *err_box,
                        }
                    }
                    RESOURCE_URI_SESSION_CAPABILITIES => {
                        match fetch_live_capabilities(&*transport, &id, &cancel) {
                            Ok(report) => {
                                let payload = json!({
                                    "caller": transport.caller(),
                                    "capabilities": report,
                                });
                                let text = serde_json::to_string(&payload)
                                    .unwrap_or_else(|_| "{}".to_owned());
                                let res = ReadResourceResult {
                                    contents: vec![ResourceContent {
                                        uri,
                                        mime_type: Some("application/json".to_owned()),
                                        text,
                                    }],
                                };
                                (
                                    JsonRpcResponse::ok(
                                        id.clone(),
                                        serde_json::to_value(res)
                                            .expect("ReadResourceResult serializes"),
                                    ),
                                    None,
                                )
                            }
                            Err(err_box) => *err_box,
                        }
                    }
                    _ => (
                        JsonRpcResponse::err(
                            Some(id.clone()),
                            ERR_RESOURCE_NOT_FOUND,
                            "resource not found or outside session scope",
                            Some(json!({ "uri": uri })),
                        ),
                        None,
                    ),
                };
                finish_worker_item(&gate, &transport, &id, &resp, terminal);
            }
        }
    }
}

fn finish_worker_item(
    gate: &SessionGate,
    transport: &Arc<dyn BrokerTransport>,
    id: &JsonRpcId,
    resp: &JsonRpcResponse,
    terminal: Option<SessionTerminationReason>,
) {
    let is_terminal = terminal.is_some();
    let (_emitted, cancelled_ids) = gate.complete_request(id, resp, terminal);
    for req_id in cancelled_ids {
        transport.cancel_request(&req_id);
    }
    if is_terminal {
        transport.disconnect();
    }
}

type CapabilitiesFetchError = Box<(JsonRpcResponse, Option<SessionTerminationReason>)>;

fn fetch_live_capabilities(
    transport: &dyn BrokerTransport,
    jsonrpc_id: &JsonRpcId,
    cancel: &CancelToken,
) -> Result<CapabilitiesReport, CapabilitiesFetchError> {
    let cap_req = ActionRequest::new(
        format!("mcp-cap-{jsonrpc_id}"),
        ActionId::new("capabilities"),
    );
    match transport.dispatch(&cap_req, cancel) {
        Ok(resp) if resp.status == ActionStatus::Ok => {
            let val = resp.result.unwrap_or_else(|| json!({}));
            serde_json::from_value::<CapabilitiesReport>(val).map_err(|err| {
                Box::new((
                    JsonRpcResponse::err(
                        Some(jsonrpc_id.clone()),
                        ERR_INTERNAL_ERROR,
                        format!("failed to decode broker capabilities report: {err}"),
                        None,
                    ),
                    None,
                ))
            })
        }
        Ok(resp) => {
            let terminal = detect_terminal_revocation(&resp);
            let code = resp
                .error
                .as_ref()
                .map_or("capabilities_failed", |e| e.code.as_str());
            let msg = resp
                .error
                .as_ref()
                .map_or("broker refused capabilities lookup", |e| e.message.as_str());
            let rpc_code = if terminal.is_some() {
                ERR_SESSION_TERMINATED
            } else {
                ERR_INTERNAL_ERROR
            };
            Err(Box::new((
                JsonRpcResponse::err(
                    Some(jsonrpc_id.clone()),
                    rpc_code,
                    msg,
                    Some(json!({
                        "status": resp.status,
                        "exit_code": resp.exit_code,
                        "code": code,
                    })),
                ),
                terminal,
            )))
        }
        Err(err) => {
            let (status, code, terminal) = classify_broker_error(&err);
            let rpc_code = if terminal.is_some() {
                ERR_SESSION_TERMINATED
            } else {
                ERR_INTERNAL_ERROR
            };
            Err(Box::new((
                JsonRpcResponse::err(
                    Some(jsonrpc_id.clone()),
                    rpc_code,
                    err.to_string(),
                    Some(json!({
                        "status": status,
                        "exit_code": status.exit_code(),
                        "code": code,
                    })),
                ),
                terminal,
            )))
        }
    }
}

fn classify_broker_error(
    err: &BrokerError,
) -> (ActionStatus, &'static str, Option<SessionTerminationReason>) {
    match err {
        BrokerError::Timeout => (ActionStatus::Timeout, "request_timeout", None),
        BrokerError::Disconnected => (
            ActionStatus::Disconnected,
            "broker_disconnected",
            Some(SessionTerminationReason::TransportDisconnected {
                reason: err.to_string(),
            }),
        ),
        BrokerError::AuthDenied(_) | BrokerError::PeerAuthFailed(_) => (
            ActionStatus::Denied,
            "auth_denied",
            Some(SessionTerminationReason::SessionRevoked {
                code: "auth_denied".to_owned(),
                reason: err.to_string(),
            }),
        ),
        BrokerError::Io(_) => (
            ActionStatus::Disconnected,
            "broker_ipc_error",
            Some(SessionTerminationReason::TransportDisconnected {
                reason: err.to_string(),
            }),
        ),
        _ => (err.to_action_status(), "broker_ipc_error", None),
    }
}

/// Build a static fallback [`SessionCapabilities`] only for offline preview contexts.
#[must_use]
pub fn offline_external_capabilities() -> SessionCapabilities {
    SessionCapabilities {
        caller_kind: "external_client".to_owned(),
        can_access_private_windows: false,
        can_mutate_organization: false,
        can_mutate_tabs: false,
        can_access_owner_only: false,
        private_step_suspended: false,
        granted_actions: Vec::new(),
    }
}
