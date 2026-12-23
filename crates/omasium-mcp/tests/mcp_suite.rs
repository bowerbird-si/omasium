#![forbid(unsafe_code)]

use omasium_broker::{
    BrokerError, BrokerHost, BrokerServer, CallerSummary, ClientHandshake, DecisionOutcome,
    LoanScope, OrganizeGrantScope, OwnerScope, PairingToken,
};
use omasium_core::{BrowserState, FakeClock, OpenTabOptions};
use omasium_engine::FakeEngine;
use omasium_mcp::{
    BrokerTransport, CancelToken, ERR_INVALID_PARAMS, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND,
    ERR_PARSE_ERROR, ERR_RESOURCE_NOT_FOUND, ERR_SERVER_NOT_INITIALIZED, InProcessBrokerTransport,
    MCP_PROTOCOL_LATEST, McpServer, RESOURCE_URI_CATALOG_ACTIONS,
    RESOURCE_URI_SESSION_CAPABILITIES, SERVER_NAME, SessionExit, SessionTerminationReason,
    UnixBrokerTransport, list_all_catalog_tools, resolve_handshake_with_env,
};
use omasium_protocol::{
    ActionCatalog, ActionId, ActionRequest, ActionResponse, ActionStatus, EXIT_DENIED,
    EXIT_DISCONNECTED, EXIT_OK, EXIT_PENDING_DECISION, EXIT_STALE_TARGET, EXIT_TIMEOUT,
    EXIT_UNSUPPORTED, ParamType,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Write, pipe};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Test Fixtures & Deterministic Helpers
// ---------------------------------------------------------------------------

struct TestBrokerFixture {
    tmp: TempDir,
    server: BrokerServer<FakeEngine>,
    shared: Arc<Mutex<BrokerHost<FakeEngine>>>,
    pairing_id: String,
    owner_token: PairingToken,
}

fn start_test_broker() -> TestBrokerFixture {
    let tmp = TempDir::new().expect("tempdir");
    let sock = tmp.path().join("broker.sock");
    let clock = Arc::new(FakeClock::default());
    let state = BrowserState::with_clock(clock);
    let engine = FakeEngine::new();
    let mut host = BrokerHost::new(state, engine);
    let (pairing_id, owner_token) = host
        .issue_owner_pairing("mcp-owner-test", OwnerScope::default())
        .expect("issue owner pairing");
    let shared = Arc::new(Mutex::new(host));
    let server = BrokerServer::bind(&sock, Arc::clone(&shared)).expect("bind broker");
    TestBrokerFixture {
        tmp,
        server,
        shared,
        pairing_id,
        owner_token,
    }
}

fn run_batch(server: &McpServer, messages: &[Value]) -> (Vec<Value>, String, SessionExit) {
    let mut input = String::new();
    for msg in messages {
        input.push_str(&serde_json::to_string(msg).expect("serialize request"));
        input.push('\n');
    }
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit = server
        .run_buffered(Cursor::new(input), &mut stdout, &mut stderr)
        .expect("run_buffered");
    let stdout_str = String::from_utf8(stdout).expect("valid utf8 stdout");
    let stderr_str = String::from_utf8(stderr).expect("valid utf8 stderr");
    let parsed: Vec<Value> = stdout_str
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid jsonrpc line"))
        .collect();
    (parsed, stderr_str, exit)
}

fn send_line(writer: &mut impl Write, msg: &Value) {
    let encoded = serde_json::to_string(msg).expect("encode json");
    writer.write_all(encoded.as_bytes()).expect("write line");
    writer.write_all(b"\n").expect("write newline");
    writer.flush().expect("flush");
}

fn read_json_line(reader: &mut impl BufRead) -> Option<Value> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read line");
    if n == 0 {
        return None;
    }
    Some(serde_json::from_str(line.trim()).expect("decode json line"))
}

/// Deterministic wrapper transport that pauses one target action behind a channel
/// barrier so tests can assert exact mid-flight cancellation, timeouts, and takeover
/// without `thread::sleep`.
struct BarrierTransport<T: BrokerTransport> {
    inner: T,
    intercept_action: String,
    entered_tx: Mutex<Option<mpsc::Sender<String>>>,
    release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    cancelled_requests: Mutex<Vec<String>>,
    wait_for_release_ignoring_cancel: bool,
}

impl<T: BrokerTransport> BarrierTransport<T> {
    fn new(
        inner: T,
        intercept_action: impl Into<String>,
        entered_tx: mpsc::Sender<String>,
        release_rx: mpsc::Receiver<()>,
        wait_for_release_ignoring_cancel: bool,
    ) -> Self {
        Self {
            inner,
            intercept_action: intercept_action.into(),
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(Some(release_rx)),
            cancelled_requests: Mutex::new(Vec::new()),
            wait_for_release_ignoring_cancel,
        }
    }

    fn cancelled_ids(&self) -> Vec<String> {
        self.cancelled_requests.lock().unwrap().clone()
    }
}

impl<T: BrokerTransport> BrokerTransport for BarrierTransport<T> {
    fn caller(&self) -> &CallerSummary {
        self.inner.caller()
    }

    fn dispatch(
        &self,
        request: &ActionRequest,
        cancel: &CancelToken,
    ) -> Result<ActionResponse, BrokerError> {
        if request.action.as_str() == self.intercept_action {
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(request.request_id.clone());
            }
            if self.wait_for_release_ignoring_cancel {
                if let Some(rx) = self.release_rx.lock().unwrap().take() {
                    let _ = rx.recv();
                }
                // Deliberately produce a LATE Ok response (with event) after release so
                // tests prove the OutputGate drops late responses after takeover/cancel!
                return Ok(ActionResponse::ok(
                    request,
                    json!({ "late_payload": "MUST_NEVER_REACH_CLIENT" }),
                ));
            }
            cancel.wait_cancelled();
            return Err(BrokerError::Disconnected);
        }
        self.inner.dispatch(request, cancel)
    }

    fn cancel_request(&self, request_id: &str) {
        self.cancelled_requests
            .lock()
            .unwrap()
            .push(request_id.to_owned());
        self.inner.cancel_request(request_id);
    }

    fn disconnect(&self) {
        self.inner.disconnect();
    }
}

// ---------------------------------------------------------------------------
// 1. Full `initialize` -> `tools/list` -> `tools/call` -> `resources/*` Roundtrip
// ---------------------------------------------------------------------------

#[test]
fn full_initialize_tools_list_tools_call_and_resources_roundtrip_over_live_broker() {
    let TestBrokerFixture {
        tmp: _tmp,
        server: broker_server,
        shared,
        pairing_id: _pairing_id,
        owner_token,
    } = start_test_broker();
    let transport = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::Owner { token: owner_token },
    )
    .expect("connect owner transport");
    let mcp = McpServer::new(transport);

    // 1. Verify pre-initialize lifecycle guard + ping + protocol errors + initialize negotiation.
    let (resps, stderr, exit) = run_batch(
        &mcp,
        &[
            // Calling tools/list before initialize must fail cleanly.
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            // Ping is permitted before initialize.
            json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }),
            // Initialize with latest supported protocol version.
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "test-client", "version": "1.0.0" }
                }
            }),
            // Notification produces NO response.
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            // Unknown notification also produces NO response.
            json!({ "jsonrpc": "2.0", "method": "notifications/unknown_noop" }),
            // Unknown method returns -32601.
            json!({ "jsonrpc": "2.0", "id": 4, "method": "no/such/method" }),
            // List tools.
            json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list" }),
            // Open window via tools/call with explicit request_id correlation.
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "window.open",
                    "arguments": { "request_id": "req-win-open-1" }
                }
            }),
            // List resources.
            json!({ "jsonrpc": "2.0", "id": 7, "method": "resources/list" }),
            // Read session capabilities resource.
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "resources/read",
                "params": { "uri": RESOURCE_URI_SESSION_CAPABILITIES }
            }),
            // Read catalog actions resource.
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "resources/read",
                "params": { "uri": RESOURCE_URI_CATALOG_ACTIONS }
            }),
            // Attempt reading an unknown / foreign-session resource URI -> -32002.
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "resources/read",
                "params": { "uri": "omasium://sessions/ext_other/targets" }
            }),
        ],
    );

    assert_eq!(exit, SessionExit::Eof);
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
    assert!(mcp.is_initialized());
    assert!(mcp.client_notified_initialized());
    assert_eq!(resps.len(), 10, "notifications must not produce responses");

    // id 1: not initialized
    assert_eq!(resps[0]["id"], json!(1));
    assert_eq!(resps[0]["error"]["code"], json!(ERR_SERVER_NOT_INITIALIZED));

    // id 2: ping
    assert_eq!(resps[1]["id"], json!(2));
    assert_eq!(resps[1]["result"], json!({}));

    // id 3: initialize
    assert_eq!(resps[2]["id"], json!(3));
    assert_eq!(
        resps[2]["result"]["protocolVersion"],
        json!(MCP_PROTOCOL_LATEST)
    );
    assert_eq!(resps[2]["result"]["serverInfo"]["name"], json!(SERVER_NAME));
    assert_eq!(
        resps[2]["result"]["capabilities"],
        json!({ "tools": { "listChanged": false }, "resources": {} })
    );

    // id 4: method not found
    assert_eq!(resps[3]["error"]["code"], json!(ERR_METHOD_NOT_FOUND));

    // id 5: tools/list matches complete ActionCatalog for Owner
    let owner_tools = resps[4]["result"]["tools"].as_array().expect("tools array");
    assert_eq!(owner_tools.len(), ActionCatalog::standard().len());

    // id 6: window.open succeeded with preserved request_id and emitted event
    assert_eq!(resps[5]["result"]["isError"], json!(false));
    let win_resp: ActionResponse =
        serde_json::from_value(resps[5]["result"]["structuredContent"].clone())
            .expect("structuredContent deserializes as canonical ActionResponse");
    assert_eq!(win_resp.status, ActionStatus::Ok);
    assert_eq!(win_resp.exit_code, EXIT_OK);
    assert_eq!(win_resp.request_id, "req-win-open-1");
    assert_eq!(win_resp.events.len(), 1);
    assert_eq!(win_resp.events[0].event_name, "window.opened");
    let win_id = win_resp.result.as_ref().unwrap()["window_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Verify content[0].text carries the exact same JSON ActionResponse
    let text_payload: ActionResponse = serde_json::from_str(
        resps[5]["result"]["content"][0]["text"]
            .as_str()
            .expect("text content"),
    )
    .expect("text content parses as ActionResponse");
    assert_eq!(text_payload, win_resp);

    // id 7: resources/list
    let resources = resps[6]["result"]["resources"]
        .as_array()
        .expect("resources array");
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0]["uri"], json!(RESOURCE_URI_CATALOG_ACTIONS));
    assert_eq!(
        resources[1]["uri"],
        json!(RESOURCE_URI_SESSION_CAPABILITIES)
    );

    // id 8: session capabilities resource
    let cap_text = resps[7]["result"]["contents"][0]["text"]
        .as_str()
        .expect("capabilities text");
    let cap_json: Value = serde_json::from_str(cap_text).expect("capabilities json");
    assert_eq!(cap_json["caller"]["kind"], json!("owner"));
    assert_eq!(
        cap_json["capabilities"]["session"]["caller_kind"],
        json!("owner")
    );
    assert_eq!(
        cap_json["capabilities"]["session"]["can_access_owner_only"],
        json!(true)
    );

    // id 9: catalog resource
    let cat_text = resps[8]["result"]["contents"][0]["text"]
        .as_str()
        .expect("catalog text");
    let cat_json: Value = serde_json::from_str(cat_text).expect("catalog json");
    assert_eq!(
        cat_json["count"].as_u64(),
        Some(ActionCatalog::standard().len() as u64)
    );

    // id 10: unknown resource rejected cleanly
    assert_eq!(resps[9]["error"]["code"], json!(ERR_RESOURCE_NOT_FOUND));

    // 2. Continue on the SAME initialized session: tab.open -> stale document_id -> stash -> undo -> close.
    let (resps2, _, _) = run_batch(
        &mcp,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": "t1",
                "method": "tools/call",
                "params": {
                    "name": "tab.open",
                    "arguments": {
                        "window_id": win_id,
                        "url": "https://omasium.dev/pr/9"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": "t2",
                "method": "tools/call",
                "params": {
                    "name": "tab.open",
                    "arguments": {
                        "window_id": win_id,
                        "url": "https://omasium.dev/docs",
                        "activate": false
                    }
                }
            }),
        ],
    );
    assert_eq!(resps2.len(), 2);
    let t1_id = resps2[0]["result"]["structuredContent"]["result"]["tab_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let t1_doc = resps2[0]["result"]["structuredContent"]["result"]["document_id"]
        .as_u64()
        .unwrap();
    let t2_id = resps2[1]["result"]["structuredContent"]["result"]["tab_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (resps3, _, _) = run_batch(
        &mcp,
        &[
            // Stale document_id returns isError: true + StaleTarget (exit code 13).
            json!({
                "jsonrpc": "2.0",
                "id": "stale",
                "method": "tools/call",
                "params": {
                    "name": "tab.activate",
                    "arguments": {
                        "tab_id": t1_id,
                        "document_id": t1_doc + 42
                    }
                }
            }),
            // Quick stash + undo.
            json!({
                "jsonrpc": "2.0",
                "id": "stash",
                "method": "tools/call",
                "params": {
                    "name": "organization.stash",
                    "arguments": {
                        "window_id": win_id,
                        "label": "MCP Stash"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": "undo",
                "method": "tools/call",
                "params": {
                    "name": "organization.undo",
                    "arguments": {}
                }
            }),
            // Close tab t2 twice: first Ok, second StaleTarget.
            json!({
                "jsonrpc": "2.0",
                "id": "close1",
                "method": "tools/call",
                "params": { "name": "tab.close", "arguments": { "tab_id": t2_id } }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": "close2",
                "method": "tools/call",
                "params": { "name": "tab.close", "arguments": { "tab_id": t2_id } }
            }),
        ],
    );

    assert_eq!(resps3[0]["result"]["isError"], json!(true));
    assert_eq!(
        resps3[0]["result"]["structuredContent"]["status"],
        json!("stale_target")
    );
    assert_eq!(
        resps3[0]["result"]["structuredContent"]["exit_code"],
        json!(EXIT_STALE_TARGET)
    );
    assert_eq!(
        resps3[0]["result"]["structuredContent"]["error"]["code"],
        json!("stale_document")
    );

    assert_eq!(resps3[1]["result"]["isError"], json!(false));
    assert_eq!(resps3[2]["result"]["isError"], json!(false));
    assert_eq!(resps3[3]["result"]["isError"], json!(false));
    assert_eq!(resps3[4]["result"]["isError"], json!(true));
    assert_eq!(
        resps3[4]["result"]["structuredContent"]["exit_code"],
        json!(EXIT_STALE_TARGET)
    );

    // 3. Verify malformed JSON, batch arrays, and invalid params return JSON-RPC errors.
    let bad_input = "{not valid json}\n[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]\n{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"tools/call\",\"params\":{\"name\":\"BAD NAME!!\"}}\n{\"jsonrpc\":\"2.0\",\"id\":100,\"method\":\"tools/call\",\"params\":{\"name\":\"tab.list\",\"arguments\":\"not-an-object\"}}\n";
    let mut bad_out = Vec::new();
    let mut bad_err = Vec::new();
    mcp.run_buffered(Cursor::new(bad_input), &mut bad_out, &mut bad_err)
        .unwrap();
    let bad_resps: Vec<Value> = String::from_utf8(bad_out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(bad_resps.len(), 4);
    assert_eq!(bad_resps[0]["error"]["code"], json!(ERR_PARSE_ERROR));
    assert_eq!(bad_resps[1]["error"]["code"], json!(ERR_INVALID_REQUEST));
    assert_eq!(bad_resps[2]["error"]["code"], json!(ERR_INVALID_PARAMS));
    assert_eq!(bad_resps[3]["error"]["code"], json!(ERR_INVALID_PARAMS));

    shared
        .lock()
        .unwrap()
        .state()
        .validate_invariants()
        .expect("browser invariants hold");
}

// ---------------------------------------------------------------------------
// 2. Catalog Parity Check: Every ActionCatalog Entry Maps to Valid JSON Schema
// ---------------------------------------------------------------------------

#[test]
fn catalog_parity_every_public_action_maps_to_valid_mcp_tool_schema() {
    let catalog = ActionCatalog::standard();
    let specs = catalog.list();
    let tools = list_all_catalog_tools(catalog);

    assert_eq!(
        tools.len(),
        specs.len(),
        "every ActionCatalog action must map 1:1 to an MCP tool"
    );

    let mut seen_names = BTreeSet::new();
    for (spec, tool) in specs.iter().zip(tools.iter()) {
        assert_eq!(tool.name, spec.id.as_str());
        assert!(
            seen_names.insert(tool.name.clone()),
            "duplicate MCP tool name '{}'",
            tool.name
        );
        assert!(
            !tool.description.trim().is_empty(),
            "tool '{}' missing description",
            tool.name
        );

        let schema = tool
            .input_schema
            .as_object()
            .expect("inputSchema must be a JSON object");
        assert_eq!(
            schema.get("type").and_then(Value::as_str),
            Some("object"),
            "tool '{}' inputSchema.type must be 'object'",
            tool.name
        );
        let props = schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("inputSchema.properties must be an object");

        // Every declared ActionSpec param must exist with a valid JSON Schema type.
        let required_set: BTreeSet<String> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| {
                let mut set = BTreeSet::new();
                for v in arr {
                    let s = v
                        .as_str()
                        .expect("required entry must be a string")
                        .to_owned();
                    assert!(
                        props.contains_key(&s),
                        "required field '{s}' missing from properties of '{}'",
                        tool.name
                    );
                    assert!(
                        set.insert(s.clone()),
                        "duplicate required field '{s}' in '{}'",
                        tool.name
                    );
                }
                set
            })
            .unwrap_or_default();

        for param in &spec.params {
            let p_schema = props
                .get(&param.name)
                .unwrap_or_else(|| {
                    panic!(
                        "param '{}' missing from inputSchema of '{}'",
                        param.name, tool.name
                    )
                })
                .as_object()
                .expect("param schema must be object");

            let expected_type = match param.param_type {
                ParamType::String => "string",
                ParamType::Integer => "integer",
                ParamType::Float => "number",
                ParamType::Boolean => "boolean",
                ParamType::StringList | ParamType::Array => "array",
                ParamType::Object => "object",
            };
            assert_eq!(
                p_schema.get("type").and_then(Value::as_str),
                Some(expected_type),
                "wrong JSON Schema type for '{}.{}'",
                tool.name,
                param.name
            );
            if param.param_type == ParamType::StringList {
                assert_eq!(
                    p_schema
                        .get("items")
                        .and_then(|i| i.get("type"))
                        .and_then(Value::as_str),
                    Some("string")
                );
            }
            if param.required {
                assert!(
                    required_set.contains(&param.name),
                    "required param '{}' not listed in required[] for '{}'",
                    param.name,
                    tool.name
                );
            }
        }

        // Verify honest annotations and metadata.
        assert!(tool.annotations.is_some());
        let meta = tool.meta.as_ref().expect("_meta present");
        assert_eq!(meta["omasium"]["action_id"], json!(spec.id.as_str()));
        if spec.human_decision_only {
            assert_eq!(
                meta["omasium"]["access"],
                json!("human_decision_only"),
                "human-decision-only action '{}' must be honestly annotated",
                tool.name
            );
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Authority Boundary: Owner-only (`note.*`, `vault`, `ext.*`, `auth.*`) & Private Tabs
// ---------------------------------------------------------------------------

#[test]
fn external_client_authority_boundary_and_human_approval_flow() {
    let TestBrokerFixture {
        tmp: _tmp,
        server: broker_server,
        shared,
        pairing_id: _pairing_id,
        owner_token: _owner_token,
    } = start_test_broker();

    // Seed an ordinary window + tab, a Private window + Private tab, an OrganizeGrant, and a Loan.
    let (win1, win2, priv_win, tab1, priv_tab, org_token, loan_token) = {
        let mut guard = shared.lock().unwrap();
        let (state, engine) = guard.state_and_engine_mut();
        let win1 = state.create_window(None).unwrap();
        let win2 = state.create_window(None).unwrap();
        let priv_win = state.create_private_window().unwrap();

        let tab1 = state
            .open_tab(
                win1,
                "https://omasium.dev/public-doc",
                OpenTabOptions::default(),
                engine,
            )
            .unwrap();
        let priv_tab = state
            .open_tab(
                priv_win,
                "https://bank.example/secret-vault-account",
                OpenTabOptions::default(),
                engine,
            )
            .unwrap();
        state.process_engine_events(engine).unwrap();
        let tab1_doc = state.tab(tab1).unwrap().current_document_id;

        let (_org_id, org_token) = guard
            .issue_organize_grant(
                "mcp-org-grant",
                OrganizeGrantScope {
                    workspace_id: None,
                    window_id: Some(win1),
                },
            )
            .unwrap();
        let (_loan_id, loan_token) = guard
            .issue_loan(LoanScope {
                tab_id: tab1,
                document_id: tab1_doc,
                text_snapshot: "Loaned excerpt only".into(),
                expires_at_ms: None,
            })
            .unwrap();
        (win1, win2, priv_win, tab1, priv_tab, org_token, loan_token)
    };

    let initial_win_count = shared.lock().unwrap().state().windows().len();

    // Connect default unprivileged ExternalClient over live Unix socket.
    let ext_transport = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::External {
            client_id: "external-agent".into(),
        },
    )
    .expect("connect external");
    let ext_mcp = McpServer::new(ext_transport);

    let (init_and_list, _, _) = run_batch(
        &ext_mcp,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "protocolVersion": "2024-11-05" }
            }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "resources/read",
                "params": { "uri": RESOURCE_URI_SESSION_CAPABILITIES }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "resources/read",
                "params": { "uri": RESOURCE_URI_CATALOG_ACTIONS }
            }),
        ],
    );

    // Negotiated backward-compatible 2024-11-05 version cleanly.
    assert_eq!(
        init_and_list[0]["result"]["protocolVersion"],
        json!("2024-11-05")
    );

    // Owner-only / forbidden tools MUST NOT be exposed in tools/list for ExternalClient.
    let ext_tools = init_and_list[1]["result"]["tools"]
        .as_array()
        .expect("ext tools array");
    let ext_tool_names: BTreeSet<&str> = ext_tools
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();

    for forbidden in [
        "note.path",
        "note.read",
        "note.write",
        "note.append",
        "note.open",
        "note.search",
        "note.delete",
        "ext.list",
        "ext.install",
        "ext.enable",
        "ext.remove",
        "setup.vault",
        "auth.passkey_check",
        "auth.passkey_ceremony",
        "auth.vault_autofill",
        "window.open_private",
        "window.open",
        "shield.status",
        "panel.toggle",
        "route.list",
        "peek.open",
        "supervision.decision_approve",
        "supervision.decision_deny",
    ] {
        assert!(
            !ext_tool_names.contains(forbidden),
            "owner-only action '{forbidden}' must NOT appear in external tools/list"
        );
    }

    // A fresh client has discovery and its own status. Every control still
    // needs approval. External schemas must never advertise use_focused.
    assert!(ext_tool_names.contains("supervision.status"));
    for tool in ext_tools {
        let name = tool["name"].as_str().unwrap();
        let access = tool["_meta"]["omasium"]["access"].as_str().unwrap();
        if matches!(
            name,
            "commands" | "describe" | "capabilities" | "supervision.status"
        ) {
            assert_eq!(access, "granted");
        } else {
            assert_eq!(
                access, "approval_required",
                "ungranted external tool '{name}' must be honestly annotated approval_required"
            );
        }
        assert!(
            tool["inputSchema"]["properties"]
                .get("use_focused")
                .is_none(),
            "external tool '{name}' must not advertise use_focused"
        );
    }

    // Session capabilities resource reports external_client honestly with zero private leaks.
    let cap_text = init_and_list[2]["result"]["contents"][0]["text"]
        .as_str()
        .unwrap();
    assert!(!cap_text.contains("secret-vault-account"));
    assert!(!cap_text.contains(&priv_win.to_string()));
    let cap_val: Value = serde_json::from_str(cap_text).unwrap();
    assert_eq!(
        cap_val["capabilities"]["session"]["caller_kind"],
        json!("external_client")
    );
    assert_eq!(
        cap_val["capabilities"]["session"]["can_access_owner_only"],
        json!(false)
    );
    assert_eq!(
        cap_val["capabilities"]["session"]["can_access_private_windows"],
        json!(false)
    );

    // Catalog actions resource also omits owner-only tools.
    let cat_text = init_and_list[3]["result"]["contents"][0]["text"]
        .as_str()
        .unwrap();
    let cat_val: Value = serde_json::from_str(cat_text).unwrap();
    let cat_ids: BTreeSet<&str> = cat_val["actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    assert!(!cat_ids.contains("note.read"));
    assert!(!cat_ids.contains("setup.vault"));
    assert!(!cat_ids.contains("ext.list"));

    // Directly invoking forbidden owner-only actions MUST return isError: true + Denied
    // (never PendingDecision, never leaking secrets, never opening a window).
    let mut deny_calls = Vec::new();
    for (idx, forbidden) in [
        "note.read",
        "note.write",
        "note.append",
        "ext.list",
        "ext.install",
        "setup.vault",
        "auth.passkey_check",
        "auth.vault_autofill",
        "window.open_private",
        "supervision.decision_approve",
    ]
    .iter()
    .enumerate()
    {
        deny_calls.push(json!({
            "jsonrpc": "2.0",
            "id": 100 + idx as i64,
            "method": "tools/call",
            "params": {
                "name": forbidden,
                "arguments": {
                    "tab_id": tab1.to_string(),
                    "text": "unauthorized write",
                    "request_approval": true
                }
            }
        }));
    }
    // Also test Private window, Private tab, `use_focused: true`, and unregistered `vault.read`.
    deny_calls.push(json!({
        "jsonrpc": "2.0",
        "id": 200,
        "method": "tools/call",
        "params": {
            "name": "tab.open",
            "arguments": {
                "window_id": priv_win.to_string(),
                "url": "https://attacker.example",
                "request_approval": true
            }
        }
    }));
    deny_calls.push(json!({
        "jsonrpc": "2.0",
        "id": 201,
        "method": "tools/call",
        "params": {
            "name": "tab.activate",
            "arguments": {
                "tab_id": priv_tab.to_string(),
                "request_approval": true
            }
        }
    }));
    deny_calls.push(json!({
        "jsonrpc": "2.0",
        "id": 202,
        "method": "tools/call",
        "params": {
            "name": "tab.open",
            "arguments": {
                "use_focused": true,
                "url": "https://example.com",
                "request_approval": true
            }
        }
    }));
    deny_calls.push(json!({
        "jsonrpc": "2.0",
        "id": 203,
        "method": "tools/call",
        "params": {
            "name": "vault.read",
            "arguments": {}
        }
    }));

    let (deny_resps, _, _) = run_batch(&ext_mcp, &deny_calls);
    for resp in &deny_resps {
        assert_eq!(resp["result"]["isError"], json!(true), "must fail: {resp}");
        let body = resp.to_string();
        assert!(
            !body.contains("secret-vault-account"),
            "must never leak private tab URL"
        );
    }
    // Owner-only calls -> Denied (11) with owner_only_action and NO decision_id.
    for resp in &deny_resps[..10] {
        let sc = &resp["result"]["structuredContent"];
        assert_eq!(sc["status"], json!("denied"));
        assert_eq!(sc["exit_code"], json!(EXIT_DENIED));
        assert_eq!(sc["error"]["code"], json!("owner_only_action"));
        assert!(sc.get("decision_id").is_none());
    }
    // Private window & Private tab -> Denied (11) with private_*_forbidden.
    assert_eq!(
        deny_resps[10]["result"]["structuredContent"]["error"]["code"],
        json!("private_window_forbidden")
    );
    assert_eq!(
        deny_resps[11]["result"]["structuredContent"]["error"]["code"],
        json!("private_tab_forbidden")
    );
    assert_eq!(
        deny_resps[12]["result"]["structuredContent"]["error"]["code"],
        json!("focused_target_forbidden")
    );
    assert_eq!(
        deny_resps[13]["result"]["structuredContent"]["exit_code"],
        json!(EXIT_UNSUPPORTED)
    );
    // Denials must never open a human window as a fallback.
    assert_eq!(
        shared.lock().unwrap().state().windows().len(),
        initial_win_count
    );

    // Human approval flow: supervision.request_grant for owner-only `note.read` is strictly Denied,
    // while `tab.open` with request_approval=true on ordinary win1 -> PendingDecision + decision_id.
    let (pending_resps, _, _) = run_batch(
        &ext_mcp,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 299,
                "method": "tools/call",
                "params": {
                    "name": "supervision.request_grant",
                    "arguments": {
                        "requested_action": "note.read",
                        "reason": "attempting to escalate to owner-only notes"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 300,
                "method": "tools/call",
                "params": {
                    "name": "tab.open",
                    "arguments": {
                        "window_id": win1.to_string(),
                        "url": "https://omasium.dev/approved-tab",
                        "request_approval": true
                    }
                }
            }),
        ],
    );
    assert_eq!(pending_resps[0]["result"]["isError"], json!(true));
    assert_eq!(
        pending_resps[0]["result"]["structuredContent"]["status"],
        json!("denied")
    );
    assert_eq!(
        pending_resps[0]["result"]["structuredContent"]["error"]["code"],
        json!("forbidden_grant_request")
    );
    let pending_sc = &pending_resps[1]["result"]["structuredContent"];
    assert_eq!(pending_resps[1]["result"]["isError"], json!(true));
    assert_eq!(pending_sc["status"], json!("pending_decision"));
    assert_eq!(pending_sc["exit_code"], json!(EXIT_PENDING_DECISION));
    assert_eq!(pending_sc["error"]["code"], json!("pending_decision"));
    let decision_id = pending_sc["decision_id"]
        .as_str()
        .expect("decision_id present")
        .to_owned();

    let read_status = || {
        let (responses, _, _) = run_batch(
            &ext_mcp,
            &[json!({
                "jsonrpc":"2.0", "id":305,"method":"tools/call",
                "params":{"name":"supervision.status","arguments":{}}
            })],
        );
        responses[0]["result"]["structuredContent"]["result"].clone()
    };
    let waiting = read_status();
    assert_eq!(waiting["decision_id"], decision_id);
    assert_eq!(waiting["requested_action"], "tab.open");
    assert_eq!(waiting["approved"], false);

    // Trusted browser chrome approves decision -> external client now sees `tab.open` as granted!
    shared
        .lock()
        .unwrap()
        .resolve_decision(&decision_id, DecisionOutcome::Approve)
        .expect("approve decision");
    let approved = read_status();
    assert_eq!(approved["pending_decision"], false);
    assert_eq!(approved["granted_actions"], json!(["tab.open"]));

    let (post_approve, _, _) = run_batch(
        &ext_mcp,
        &[
            json!({ "jsonrpc": "2.0", "id": 301, "method": "tools/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 302,
                "method": "tools/call",
                "params": {
                    "name": "tab.open",
                    "arguments": {
                        "window_id": win1.to_string(),
                        "url": "https://omasium.dev/approved-tab"
                    }
                }
            }),
            // Even with `tab.open` granted on win1, Private window stays strictly denied!
            json!({
                "jsonrpc": "2.0",
                "id": 303,
                "method": "tools/call",
                "params": {
                    "name": "tab.open",
                    "arguments": {
                        "window_id": priv_win.to_string(),
                        "url": "https://omasium.dev/nope"
                    }
                }
            }),
        ],
    );
    let tab_open_tool = post_approve[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "tab.open")
        .expect("tab.open listed");
    assert_eq!(
        tab_open_tool["_meta"]["omasium"]["access"],
        json!("granted")
    );
    assert_eq!(post_approve[1]["result"]["isError"], json!(false));
    assert_eq!(post_approve[2]["result"]["isError"], json!(true));
    assert_eq!(
        post_approve[2]["result"]["structuredContent"]["error"]["code"],
        json!("private_window_forbidden")
    );

    // Private Step suspends external commands immediately, even with an active grant.
    shared.lock().unwrap().enter_private_step(None);
    let (susp_resps, _, _) = run_batch(
        &ext_mcp,
        &[json!({
            "jsonrpc": "2.0",
            "id": 304,
            "method": "tools/call",
            "params": {
                "name": "tab.open",
                "arguments": {
                    "window_id": win1.to_string(),
                    "url": "https://omasium.dev/during-private-step"
                }
            }
        })],
    );
    assert_eq!(susp_resps[0]["result"]["isError"], json!(true));
    assert_eq!(
        susp_resps[0]["result"]["structuredContent"]["error"]["code"],
        json!("private_step_suspended")
    );
    shared.lock().unwrap().leave_private_step(None);

    // Verify OrganizeGrant (in-process BrokerHost adapter) sees ONLY scoped non-private win1.
    let org_transport = InProcessBrokerTransport::authenticate(
        Arc::clone(&shared),
        &ClientHandshake::OrganizeGrant { token: org_token },
    )
    .expect("in-process organize grant");
    let org_mcp = McpServer::new(org_transport);
    let (org_resps, _, _) = run_batch(
        &org_mcp,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "window.list", "arguments": {} }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "organization.stash", "arguments": { "window_id": win2.to_string() } }
            }),
        ],
    );
    let org_tool_names: BTreeSet<&str> = org_resps[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(org_tool_names.contains("organization.stash"));
    assert!(!org_tool_names.contains("note.read"));
    assert!(!org_tool_names.contains("tab.open"));
    let org_wins = org_resps[2]["result"]["structuredContent"]["result"]["windows"]
        .as_array()
        .unwrap();
    assert_eq!(org_wins.len(), 1);
    assert_eq!(org_wins[0]["window_id"], json!(win1.to_string()));
    assert_eq!(org_resps[3]["result"]["isError"], json!(true));
    assert_eq!(
        org_resps[3]["result"]["structuredContent"]["error"]["code"],
        json!("out_of_grant_scope")
    );

    // Verify Loan caller only sees discovery + loan.read and cannot mutate.
    let loan_transport = InProcessBrokerTransport::authenticate(
        Arc::clone(&shared),
        &ClientHandshake::Loan { token: loan_token },
    )
    .expect("in-process loan");
    let loan_mcp = McpServer::new(loan_transport);
    let (loan_resps, _, _) = run_batch(
        &loan_mcp,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "loan.read", "arguments": {} }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "tab.list", "arguments": {} }
            }),
        ],
    );
    let loan_tool_names: BTreeSet<&str> = loan_resps[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(loan_tool_names.contains("loan.read"));
    assert!(!loan_tool_names.contains("tab.open"));
    assert_eq!(loan_resps[2]["result"]["isError"], json!(false));
    assert_eq!(
        loan_resps[2]["result"]["structuredContent"]["result"]["text"],
        json!("Loaned excerpt only")
    );
    assert_eq!(loan_resps[3]["result"]["isError"], json!(true));
    assert_eq!(
        loan_resps[3]["result"]["structuredContent"]["error"]["code"],
        json!("loan_read_only")
    );
}

// ---------------------------------------------------------------------------
// 4. Mid-Flight `notifications/cancelled` & Deadline Timeout Drop Late Results
// ---------------------------------------------------------------------------

#[test]
fn mid_flight_cancellation_and_deadline_timeout_drop_late_results() {
    let TestBrokerFixture {
        tmp: _tmp,
        server: broker_server,
        shared,
        pairing_id: _pairing_id,
        owner_token,
    } = start_test_broker();
    let (win_id, tab_id) = {
        let mut guard = shared.lock().unwrap();
        let (state, engine) = guard.state_and_engine_mut();
        let w = state.create_window(None).unwrap();
        let t = state
            .open_tab(
                w,
                "https://omasium.dev/wait",
                OpenTabOptions::default(),
                engine,
            )
            .unwrap();
        state.process_engine_events(engine).unwrap();
        (w, t)
    };

    // Part A: Client-initiated `notifications/cancelled` drops late result, keeps session healthy.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let unix = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::Owner {
            token: owner_token.clone(),
        },
    )
    .unwrap();
    let barrier = Arc::new(BarrierTransport::new(
        unix,
        "tab.reload",
        entered_tx,
        release_rx,
        true,
    ));
    let mcp = Arc::new(McpServer::with_shared_transport(
        Arc::clone(&barrier) as Arc<dyn BrokerTransport>
    ));
    let handle = mcp.handle();

    let (stdin_rx, mut stdin_tx) = pipe().expect("stdin pipe");
    let (stdout_rx, stdout_tx) = pipe().expect("stdout pipe");
    let mut stdout_reader = BufReader::new(stdout_rx);

    let srv = Arc::clone(&mcp);
    let srv_thread = thread::spawn(move || {
        let mut stderr = Vec::new();
        srv.run_io(BufReader::new(stdin_rx), stdout_tx, &mut stderr)
            .expect("server run")
    });

    send_line(
        &mut stdin_tx,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let init_r = read_json_line(&mut stdout_reader).expect("init response");
    assert_eq!(init_r["id"], json!(1));

    // Launch slow `tab.reload` (id 10).
    send_line(
        &mut stdin_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "tab.reload",
                "arguments": { "tab_id": tab_id.to_string(), "request_id": "slow-reload-10" }
            }
        }),
    );
    let active_req_id = entered_rx.recv().expect("tab.reload entered transport");
    assert_eq!(active_req_id, "slow-reload-10");

    // Control plane stays responsive while tool call is in-flight.
    send_line(
        &mut stdin_tx,
        &json!({ "jsonrpc": "2.0", "id": 11, "method": "ping" }),
    );
    let ping_r = read_json_line(&mut stdout_reader).expect("ping response");
    assert_eq!(ping_r["id"], json!(11));
    assert_eq!(ping_r["result"], json!({}));

    // Cancel id 10 mid-flight.
    send_line(
        &mut stdin_tx,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 10, "reason": "user hit escape" }
        }),
    );

    // Confirm server processed cancellation by doing a control-plane ping barrier.
    send_line(
        &mut stdin_tx,
        &json!({ "jsonrpc": "2.0", "id": 12, "method": "ping" }),
    );
    let ping2 = read_json_line(&mut stdout_reader).expect("ping2 response");
    assert_eq!(ping2["id"], json!(12));
    assert_eq!(barrier.cancelled_ids(), vec!["slow-reload-10".to_owned()]);

    // Now release the slow backend so it yields a LATE Ok result, then dispatch id 13 (`tab.list`).
    release_tx.send(()).unwrap();
    send_line(
        &mut stdin_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": { "name": "tab.list", "arguments": { "window_id": win_id.to_string() } }
        }),
    );

    // The next response on stdout MUST be id 13 — late result for cancelled id 10 was DROPPED!
    let next_resp = read_json_line(&mut stdout_reader).expect("tab.list response");
    assert_eq!(
        next_resp["id"],
        json!(13),
        "cancelled request 10 must never emit its late result"
    );
    assert_eq!(next_resp["result"]["isError"], json!(false));

    drop(stdin_tx);
    assert_eq!(srv_thread.join().unwrap(), SessionExit::Eof);
    assert!(read_json_line(&mut stdout_reader).is_none());
    let metrics = handle.metrics();
    assert_eq!(metrics.cancelled_requests, 1);
    assert_eq!(metrics.dropped_late_results, 1);

    // Part B: Per-request deadline (`timeout_ms`) aborts stalled call and drops late result.
    let (t_entered_tx, t_entered_rx) = mpsc::channel();
    let (t_release_tx, t_release_rx) = mpsc::channel();
    let unix2 = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::Owner { token: owner_token },
    )
    .unwrap();
    let barrier2 = Arc::new(BarrierTransport::new(
        unix2,
        "tab.reload",
        t_entered_tx,
        t_release_rx,
        true,
    ));
    let mcp2 = Arc::new(McpServer::with_shared_transport(
        Arc::clone(&barrier2) as Arc<dyn BrokerTransport>
    ));
    let handle2 = mcp2.handle();

    let (stdin2_rx, mut stdin2_tx) = pipe().unwrap();
    let (stdout2_rx, stdout2_tx) = pipe().unwrap();
    let mut stdout2_reader = BufReader::new(stdout2_rx);
    let srv2 = Arc::clone(&mcp2);
    let srv2_thread = thread::spawn(move || {
        let mut stderr = Vec::new();
        srv2.run_io(BufReader::new(stdin2_rx), stdout2_tx, &mut stderr)
            .unwrap()
    });

    send_line(
        &mut stdin2_tx,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    );
    let _ = read_json_line(&mut stdout2_reader).unwrap();

    send_line(
        &mut stdin2_tx,
        &json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "tab.reload",
                "arguments": { "tab_id": tab_id.to_string(), "timeout_ms": 40 }
            }
        }),
    );
    let _ = t_entered_rx.recv().unwrap();

    // Deadline watcher fires BEFORE `t_release_tx` is released.
    let timeout_resp = read_json_line(&mut stdout2_reader).expect("timeout response");
    assert_eq!(timeout_resp["id"], json!(20));
    assert_eq!(timeout_resp["result"]["isError"], json!(true));
    assert_eq!(
        timeout_resp["result"]["structuredContent"]["status"],
        json!("timeout")
    );
    assert_eq!(
        timeout_resp["result"]["structuredContent"]["exit_code"],
        json!(EXIT_TIMEOUT)
    );
    assert_eq!(
        timeout_resp["result"]["structuredContent"]["error"]["code"],
        json!("request_timeout")
    );

    // Release slow backend late -> late result dropped, clean EOF.
    t_release_tx.send(()).unwrap();
    drop(stdin2_tx);
    assert_eq!(srv2_thread.join().unwrap(), SessionExit::Eof);
    assert!(read_json_line(&mut stdout2_reader).is_none());
    assert_eq!(handle2.metrics().timed_out_requests, 1);
    assert_eq!(handle2.metrics().dropped_late_results, 1);
}

// ---------------------------------------------------------------------------
// 5. BWB-1622: Takeover / Revocation Interruption & Second-Client Isolation
// ---------------------------------------------------------------------------

#[test]
fn bwb_1622_takeover_and_revocation_isolate_second_client_and_seal_taken_over_client() {
    let TestBrokerFixture {
        tmp: _tmp,
        server: broker_server,
        shared,
        pairing_id: owner_pairing_id,
        owner_token,
    } = start_test_broker();
    let (win1, tab1) = {
        let mut guard = shared.lock().unwrap();
        let (state, engine) = guard.state_and_engine_mut();
        let w = state.create_window(None).unwrap();
        let t = state
            .open_tab(
                w,
                "https://omasium.dev/shared-workspace",
                OpenTabOptions::default(),
                engine,
            )
            .unwrap();
        state.process_engine_events(engine).unwrap();
        (w, t)
    };

    // Connect TWO independent ExternalClient MCP sessions (`client_a` and `client_b`)
    // simultaneously to ONE live BrokerServer.
    let raw_a = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::External {
            client_id: "agent-a".into(),
        },
    )
    .expect("connect client_a");
    let raw_b = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::External {
            client_id: "agent-b".into(),
        },
    )
    .expect("connect client_b");

    let session_a_id = raw_a.caller().id.clone();
    let session_b_id = raw_b.caller().id.clone();
    assert_ne!(
        session_a_id, session_b_id,
        "each MCP client must receive its own distinct broker session ID"
    );

    // Grant both sessions `tab.list`, `tab.open`, and `tab.reload` on win1.
    {
        let mut guard = shared.lock().unwrap();
        for sid in [&session_a_id, &session_b_id] {
            for act in ["tab.list", "tab.open", "tab.reload"] {
                assert!(guard.grant_external_action(sid, ActionId::new(act), Some(win1), None));
            }
        }
    }

    // Wrap client_a's transport with a deterministic in-flight barrier on `tab.reload`.
    let (a_entered_tx, a_entered_rx) = mpsc::channel();
    let (a_release_tx, a_release_rx) = mpsc::channel();
    let transport_a = Arc::new(BarrierTransport::new(
        raw_a,
        "tab.reload",
        a_entered_tx,
        a_release_rx,
        true,
    ));

    let mcp_a = Arc::new(McpServer::with_shared_transport(
        Arc::clone(&transport_a) as Arc<dyn BrokerTransport>
    ));
    let handle_a = mcp_a.handle();

    let mcp_b = Arc::new(McpServer::new(raw_b));
    let handle_b = mcp_b.handle();

    // Wire live duplex stdio pipes for BOTH simultaneous MCP sessions.
    let (a_in_r, mut a_in_w) = pipe().unwrap();
    let (a_out_r, a_out_w) = pipe().unwrap();
    let mut a_stdout = BufReader::new(a_out_r);

    let (b_in_r, mut b_in_w) = pipe().unwrap();
    let (b_out_r, b_out_w) = pipe().unwrap();
    let mut b_stdout = BufReader::new(b_out_r);

    let thread_a = {
        let srv = Arc::clone(&mcp_a);
        thread::spawn(move || {
            let mut stderr = Vec::new();
            srv.run_io(BufReader::new(a_in_r), a_out_w, &mut stderr)
                .expect("client_a run")
        })
    };
    let thread_b = {
        let srv = Arc::clone(&mcp_b);
        thread::spawn(move || {
            let mut stderr = Vec::new();
            srv.run_io(BufReader::new(b_in_r), b_out_w, &mut stderr)
                .expect("client_b run")
        })
    };

    // Both client_a and client_b initialize and confirm live operation.
    for (w, r) in [(&mut a_in_w, &mut a_stdout), (&mut b_in_w, &mut b_stdout)] {
        send_line(
            w,
            &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
        );
        let init = read_json_line(r).expect("init");
        assert_eq!(init["id"], json!(1));
        send_line(
            w,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        );
        send_line(
            w,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "tab.list", "arguments": { "window_id": win1.to_string() } }
            }),
        );
        let list_r = read_json_line(r).expect("tab.list");
        assert_eq!(list_r["result"]["isError"], json!(false));
    }

    // Start an active wait/request on client_a (id 100).
    send_line(
        &mut a_in_w,
        &json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "tools/call",
            "params": {
                "name": "tab.reload",
                "arguments": { "tab_id": tab1.to_string(), "request_id": "a-inflight-100" }
            }
        }),
    );
    assert_eq!(a_entered_rx.recv().unwrap(), "a-inflight-100");
    assert_eq!(handle_a.active_request_count(), 1);

    // Trigger human takeover + broker revocation on client_a ONLY while id 100 is in-flight!
    assert!(
        shared
            .lock()
            .unwrap()
            .revoke_external_session(&session_a_id)
    );
    handle_a.trigger_takeover("human owner took over tab");

    // 1. client_a IMMEDIATELY receives ONE clean interruption response (before release_tx!)
    let interrupt = read_json_line(&mut a_stdout).expect("clean interruption frame");
    assert_eq!(interrupt["id"], json!(100));
    assert_eq!(interrupt["result"]["isError"], json!(true));
    let interrupt_sc = &interrupt["result"]["structuredContent"];
    assert_eq!(interrupt_sc["status"], json!("disconnected"));
    assert_eq!(interrupt_sc["exit_code"], json!(EXIT_DISCONNECTED));
    assert_eq!(interrupt_sc["interrupted"], json!(true));
    assert_eq!(interrupt_sc["error"]["code"], json!("session_taken_over"));

    // 2. Output gate dropped client_a's stdout immediately -> immediate EOF, ZERO further bytes!
    assert!(
        read_json_line(&mut a_stdout).is_none(),
        "taken-over client_a must receive ZERO further output or events"
    );

    // 3. Release the slow backend so it produces a LATE Ok result, AND send another request
    //    into client_a's stdin — neither may produce output or mutate browser state!
    a_release_tx.send(()).unwrap();
    let _ = writeln!(
        a_in_w,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 101,
            "method": "tools/call",
            "params": {
                "name": "tab.open",
                "arguments": {
                    "window_id": win1.to_string(),
                    "url": "https://omasium.dev/must-not-open"
                }
            }
        })
    );
    let _ = a_in_w.flush();
    drop(a_in_w);

    let exit_a = thread_a.join().unwrap();
    assert!(matches!(
        exit_a,
        SessionExit::Terminated(SessionTerminationReason::HumanTakeover { .. })
    ));
    assert_eq!(
        transport_a.cancelled_ids(),
        vec!["a-inflight-100".to_owned()]
    );
    let metrics_a = handle_a.metrics();
    assert_eq!(
        metrics_a.dropped_late_results, 1,
        "late result from taken-over call must be dropped"
    );
    assert!(
        !shared
            .lock()
            .unwrap()
            .state()
            .tabs()
            .iter()
            .any(|t| t.current_url.contains("must-not-open")),
        "post-takeover request from client_a must never execute on broker"
    );

    // 4. Meanwhile, second independent MCP client (`client_b`) continues operating cleanly!
    assert!(!handle_b.is_terminated());
    send_line(
        &mut b_in_w,
        &json!({
            "jsonrpc": "2.0",
            "id": 200,
            "method": "tools/call",
            "params": {
                "name": "tab.open",
                "arguments": {
                    "window_id": win1.to_string(),
                    "url": "https://omasium.dev/client-b-unaffected"
                }
            }
        }),
    );
    let b_open = read_json_line(&mut b_stdout).expect("client_b tab.open response");
    assert_eq!(b_open["id"], json!(200));
    assert_eq!(b_open["result"]["isError"], json!(false));
    assert_eq!(b_open["result"]["structuredContent"]["status"], json!("ok"));

    // client_b reads its own session capabilities and NEVER sees client_a's session ID.
    send_line(
        &mut b_in_w,
        &json!({
            "jsonrpc": "2.0",
            "id": 201,
            "method": "resources/read",
            "params": { "uri": RESOURCE_URI_SESSION_CAPABILITIES }
        }),
    );
    let b_cap = read_json_line(&mut b_stdout).expect("client_b capabilities");
    let b_cap_text = b_cap["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(b_cap_text.contains(&session_b_id));
    assert!(
        !b_cap_text.contains(&session_a_id),
        "client_b must never observe client_a's session identity"
    );

    drop(b_in_w);
    assert_eq!(thread_b.join().unwrap(), SessionExit::Eof);

    // 5. Broker-side revocation WITHOUT local takeover call also seals stdout after returning
    //    the single canonical `session_revoked` denial (suppressing any further queued requests).
    let raw_c = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::External {
            client_id: "agent-c".into(),
        },
    )
    .unwrap();
    let session_c_id = raw_c.caller().id.clone();
    let mcp_c = McpServer::new(raw_c);
    let (c_init, _, _) = run_batch(
        &mcp_c,
        &[json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} })],
    );
    assert_eq!(c_init.len(), 1);
    assert!(
        shared
            .lock()
            .unwrap()
            .revoke_external_session(&session_c_id)
    );
    let (c_after_revoke, _, c_exit) = run_batch(
        &mcp_c,
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "tab.list", "arguments": { "window_id": win1.to_string() } }
            }),
            // Queued behind revoked call: MUST receive zero output!
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "commands", "arguments": {} }
            }),
        ],
    );
    assert_eq!(
        c_after_revoke.len(),
        1,
        "broker-revoked session must emit only the terminal revocation denial and zero further output"
    );
    assert_eq!(
        c_after_revoke[0]["result"]["structuredContent"]["error"]["code"],
        json!("session_revoked")
    );
    assert!(matches!(
        c_exit,
        SessionExit::Terminated(SessionTerminationReason::SessionRevoked { .. })
    ));

    // 6. Reconnects NEVER replay actions or recover expired/revoked authority.
    let reconnected = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::External {
            client_id: "agent-a".into(),
        },
    )
    .unwrap();
    assert_ne!(reconnected.caller().id, session_a_id);
    let mcp_reconnected = McpServer::new(reconnected);
    let (rec_resps, _, _) = run_batch(
        &mcp_reconnected,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "tab.open",
                    "arguments": {
                        "window_id": win1.to_string(),
                        "url": "https://omasium.dev/recovered"
                    }
                }
            }),
        ],
    );
    assert_eq!(rec_resps[1]["result"]["isError"], json!(true));
    assert_eq!(
        rec_resps[1]["result"]["structuredContent"]["error"]["code"],
        json!("unapproved_mutation")
    );

    // Revoking an owner pairing token prevents any reconnect from recovering owner authority.
    assert!(
        shared
            .lock()
            .unwrap()
            .revoke_owner_pairing(&owner_pairing_id)
    );
    let owner_reconnect = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::Owner { token: owner_token },
    );
    assert!(matches!(owner_reconnect, Err(BrokerError::AuthDenied(_))));
}

// ---------------------------------------------------------------------------
// 6. CLI Binary, Offline Flags, Token Sources & Zero Secret Leakage
// ---------------------------------------------------------------------------

#[test]
fn cli_binary_offline_flags_token_file_and_zero_token_leakage() {
    let bin = env!("CARGO_BIN_EXE_omasium-mcp");

    // 1. `--help` succeeds without a running browser and exposes no `--owner` flag.
    let help = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(help.status.success());
    let help_stdout = String::from_utf8(help.stdout).unwrap();
    assert!(help_stdout.contains("--socket"));
    assert!(help_stdout.contains("--token"));
    assert!(help_stdout.contains("--print-tools"));
    assert!(
        !help_stdout.contains("--owner"),
        "process must never be able to claim owner authority via CLI flag"
    );

    // 2. `--version` succeeds without a running browser.
    let ver = Command::new(bin)
        .arg("--version")
        .output()
        .expect("run --version");
    assert!(ver.status.success());
    assert!(
        String::from_utf8(ver.stdout)
            .unwrap()
            .contains("omasium-mcp")
    );

    // 3. `--print-tools` works offline and outputs every ActionCatalog entry with valid schema.
    let print_tools = Command::new(bin)
        .arg("--print-tools")
        .output()
        .expect("run --print-tools");
    assert!(print_tools.status.success());
    assert!(print_tools.stderr.is_empty());
    let parsed_tools: Value =
        serde_json::from_slice(&print_tools.stdout).expect("valid JSON from --print-tools");
    assert_eq!(
        parsed_tools["count"].as_u64(),
        Some(ActionCatalog::standard().len() as u64)
    );
    assert_eq!(
        parsed_tools["tools"].as_array().unwrap().len(),
        ActionCatalog::standard().len()
    );

    // 4. Live subprocess with `--token <file>` completes real MCP stdio roundtrip and NEVER logs token.
    let TestBrokerFixture {
        tmp,
        server: broker_server,
        shared,
        pairing_id: _pairing_id,
        owner_token,
    } = start_test_broker();
    let token_file = tmp.path().join("owner.token");
    fs::write(&token_file, format!("{}\n", owner_token.as_str())).unwrap();

    let mut child = Command::new(bin)
        .arg("--socket")
        .arg(broker_server.socket_path())
        .arg("--token")
        .arg(&token_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn omasium-mcp");

    {
        let mut child_in = child.stdin.take().unwrap();
        writeln!(
            child_in,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })
        )
        .unwrap();
        writeln!(
            child_in,
            "{}",
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
        )
        .unwrap();
        writeln!(
            child_in,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "window.open", "arguments": {} } })
        )
        .unwrap();
    }

    let output = child.wait_with_output().expect("wait child");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let out_str = String::from_utf8(output.stdout).unwrap();
    let err_str = String::from_utf8(output.stderr).unwrap();
    assert!(!out_str.contains(owner_token.as_str()));
    assert!(!err_str.contains(owner_token.as_str()));
    let lines: Vec<Value> = out_str
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0]["result"]["serverInfo"]["name"],
        json!("omasium-mcp")
    );
    assert_eq!(lines[1]["result"]["isError"], json!(false));
    assert_eq!(shared.lock().unwrap().state().windows().len(), 1);

    // 5. Forged token passed via env var MUST fail with EXIT_DENIED and NEVER leak the secret.
    let forged_secret = "omap_forged_super_secret_token_do_not_log_987654321";
    let forged = Command::new(bin)
        .arg("--socket")
        .arg(broker_server.socket_path())
        .arg("--token")
        .arg("env:OMASIUM_FORGED_TEST_TOKEN")
        .env("OMASIUM_FORGED_TEST_TOKEN", forged_secret)
        .output()
        .expect("run with forged token");
    assert_eq!(forged.status.code(), Some(EXIT_DENIED));
    let forged_out = String::from_utf8(forged.stdout).unwrap();
    let forged_err = String::from_utf8(forged.stderr).unwrap();
    assert!(forged_out.is_empty());
    assert!(!forged_out.contains(forged_secret));
    assert!(!forged_err.contains(forged_secret));

    // 6. Missing broker socket exits with EXIT_DISCONNECTED and keeps stdout clean.
    let missing = Command::new(bin)
        .arg("--socket")
        .arg(tmp.path().join("does-not-exist.sock"))
        .output()
        .expect("run missing socket");
    assert_eq!(missing.status.code(), Some(EXIT_DISCONNECTED));
    assert!(missing.stdout.is_empty());
    assert!(!missing.stderr.is_empty());
}

#[test]
fn token_resolution_defaults_external_and_never_leaks_secrets() {
    // No token -> unprivileged ExternalClient.
    let hs = resolve_handshake_with_env(None, "my-mcp-client", |_| None).unwrap();
    assert_eq!(
        hs,
        ClientHandshake::External {
            client_id: "my-mcp-client".into()
        }
    );

    // Env fallback detects token kind strictly from prefix.
    let hs_org = resolve_handshake_with_env(None, "x", |k| {
        (k == "OMASIUM_TOKEN").then(|| "omag_abc123".into())
    })
    .unwrap();
    assert!(matches!(hs_org, ClientHandshake::OrganizeGrant { .. }));

    let hs_loan = resolve_handshake_with_env(Some("env:CUSTOM_LOAN"), "x", |k| {
        (k == "CUSTOM_LOAN").then(|| "omal_xyz789".into())
    })
    .unwrap();
    assert!(matches!(hs_loan, ClientHandshake::Loan { .. }));

    // Unknown non-file/non-env token string returns error WITHOUT echoing the secret.
    let mystery_secret = "not_a_file_secret_value_abc999";
    let err = resolve_handshake_with_env(Some(mystery_secret), "x", |_| None).unwrap_err();
    assert!(!err.to_string().contains(mystery_secret));
    assert!(!format!("{err:?}").contains(mystery_secret));
}

// ---------------------------------------------------------------------------
// 7. Page Automation & Workflow Contract Parity (`page.*` and `workflow.run`)
// ---------------------------------------------------------------------------

#[test]
fn page_and_workflow_automation_actions_mcp_catalog_and_invocation_parity() {
    use omasium_mcp::build_action_request_from_tool_call;
    use omasium_protocol::AuthorityRequirement;

    let catalog = ActionCatalog::standard();
    let automation_specs: Vec<_> = catalog
        .list()
        .into_iter()
        .filter(|spec| spec.id.as_str().starts_with("page.") || spec.id.as_str() == "workflow.run")
        .collect();

    let expected_shipped = [
        "page.origin",
        "page.snapshot",
        "page.read_text",
        "page.select_option",
        "page.canvas_view",
        "page.choose_file",
        "page.click",
        "page.fill",
        "page.press",
        "page.wait",
        "page.eval",
        "page.extract_markdown",
        "workflow.run",
    ];
    for id in expected_shipped {
        assert!(
            automation_specs.iter().any(|s| s.id.as_str() == id),
            "expected '{id}' in ActionCatalog"
        );
    }

    // 1. Offline `--print-tools` exposes every `page.*` and `workflow.run` tool with full JSON Schema parity.
    let bin = env!("CARGO_BIN_EXE_omasium-mcp");
    let print_tools = Command::new(bin)
        .arg("--print-tools")
        .output()
        .expect("run --print-tools");
    assert!(print_tools.status.success());
    let parsed: Value = serde_json::from_slice(&print_tools.stdout).expect("valid JSON");
    let tools_by_name: std::collections::BTreeMap<&str, &Value> = parsed["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();

    for spec in &automation_specs {
        let tool = tools_by_name
            .get(spec.id.as_str())
            .unwrap_or_else(|| panic!("--print-tools missing automation tool '{}'", spec.id));
        let schema = tool["inputSchema"].as_object().unwrap();
        assert_eq!(schema["type"], json!("object"));
        let props = schema["properties"].as_object().unwrap();

        // All `page.*` and `workflow.run` actions target tabs and must advertise `tab_id`.
        assert!(
            props.contains_key("tab_id"),
            "MCP tool '{}' must expose 'tab_id' target property",
            spec.id
        );

        let required: BTreeSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        for param in &spec.params {
            let p_schema = props
                .get(&param.name)
                .unwrap_or_else(|| {
                    panic!(
                        "MCP tool '{}' missing catalog param '{}'",
                        spec.id, param.name
                    )
                })
                .as_object()
                .unwrap();
            let expected_type = match param.param_type {
                ParamType::String => "string",
                ParamType::Integer => "integer",
                ParamType::Float => "number",
                ParamType::Boolean => "boolean",
                ParamType::StringList | ParamType::Array => "array",
                ParamType::Object => "object",
            };
            assert_eq!(
                p_schema["type"],
                json!(expected_type),
                "schema type mismatch for '{}.{}'",
                spec.id,
                param.name
            );
            assert_eq!(
                required.contains(param.name.as_str()),
                param.required,
                "required flag mismatch for '{}.{}'",
                spec.id,
                param.name
            );
        }

        // Read-only annotations for origin, snapshot, scoped text, canvas view & markdown extraction.
        if matches!(
            spec.id.as_str(),
            "page.origin"
                | "page.snapshot"
                | "page.read_text"
                | "page.canvas_view"
                | "page.extract_markdown"
        ) {
            assert_eq!(
                tool["annotations"]["readOnlyHint"],
                json!(true),
                "'{}' should be annotated readOnlyHint=true",
                spec.id
            );
        }
    }

    // 2. `build_action_request_from_tool_call` maps targets, action args, and `timeout_ms` cleanly.
    let cases: &[(&str, Value, bool)] = &[
        ("page.origin", json!({ "tab_id": "tab_1" }), false),
        (
            "page.snapshot",
            json!({ "tab_id": "tab_1", "timeout_ms": 4000 }),
            false,
        ),
        (
            "page.read_text",
            json!({ "tab_id": "tab_1", "scope": "dialog", "offset": 0, "max_chars": 4000 }),
            false,
        ),
        (
            "page.select_option",
            json!({ "tab_id": "tab_1", "role": "combobox", "name": "Storage", "label": "2 x 960 GB NVMe", "timeout_ms": 5000 }),
            true,
        ),
        (
            "page.canvas_view",
            json!({ "tab_id": "tab_1", "selector": "canvas.kvm", "max_width": 800, "max_height": 600, "reason": "Inspect boot screen" }),
            false,
        ),
        (
            "page.choose_file",
            json!({ "tab_id": "tab_1", "selector": "input[type=file]", "reason": "Attach local ISO" }),
            false,
        ),
        (
            "page.click",
            json!({ "tab_id": "tab_1", "role": "button", "name": "Submit", "force": true, "timeout_ms": 7500 }),
            true,
        ),
        (
            "page.fill",
            json!({ "tab_id": "tab_1", "selector": "#q", "value": "omasium", "timeout_ms": 6000 }),
            true,
        ),
        (
            "page.press",
            json!({ "tab_id": "tab_1", "key": "Enter", "ref": "@e2" }),
            false,
        ),
        (
            "page.wait",
            json!({ "tab_id": "tab_1", "url": "https://omasium.dev/", "timeout_ms": 9000 }),
            true,
        ),
        (
            "page.eval",
            json!({ "use_focused": true, "expression": "document.title" }),
            false,
        ),
        (
            "page.extract_markdown",
            json!({ "tab_id": "tab_1", "mode": "article" }),
            false,
        ),
        (
            "workflow.run",
            json!({ "tab_id": "tab_1", "script": "return 1", "timeout_ms": 12000 }),
            true,
        ),
    ];

    for (action_name, args, expects_timeout_in_args) in cases {
        let req = build_action_request_from_tool_call(
            action_name,
            Some(args.clone()),
            format!("req-{action_name}"),
            catalog,
        )
        .unwrap_or_else(|e| panic!("tool call mapping failed for '{action_name}': {e}"));
        assert_eq!(req.action.as_str(), *action_name);
        if let Some(tid) = args.get("tab_id").and_then(Value::as_str) {
            assert_eq!(req.target.tab_id.as_deref(), Some(tid));
        }
        if args.get("use_focused").and_then(Value::as_bool) == Some(true) {
            assert!(req.target.use_focused);
        }
        if let Some(ms) = args.get("timeout_ms").and_then(Value::as_u64) {
            assert_eq!(req.timeout_ms, Some(ms));
            if *expects_timeout_in_args {
                assert_eq!(
                    req.args.get("timeout_ms").and_then(Value::as_u64),
                    Some(ms),
                    "declared timeout_ms param must be preserved in req.args for '{action_name}'"
                );
            } else {
                assert!(
                    req.args.get("timeout_ms").is_none(),
                    "envelope-only timeout_ms should be stripped from req.args for '{action_name}'"
                );
            }
        }
    }

    // 3. Live MCP session visibility & authority boundaries for Owner vs ExternalClient.
    let TestBrokerFixture {
        tmp: _tmp,
        server: broker_server,
        shared: _shared,
        pairing_id: _pairing_id,
        owner_token,
    } = start_test_broker();

    // Owner sees every `page.*` and `workflow.run` tool as `granted`.
    let owner_transport = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::Owner { token: owner_token },
    )
    .expect("connect owner");
    let owner_mcp = McpServer::new(owner_transport);
    let (owner_resps, _, _) = run_batch(
        &owner_mcp,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        ],
    );
    let owner_tools: std::collections::BTreeMap<&str, &Value> = owner_resps[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();
    for spec in &automation_specs {
        let tool = owner_tools.get(spec.id.as_str()).unwrap_or_else(|| {
            panic!("owner tools/list missing '{}'", spec.id);
        });
        assert_eq!(tool["_meta"]["omasium"]["access"], json!("granted"));
    }

    // ExternalClient hides OwnerOnly automation tools (`page.eval`, `workflow.run`, `page.copy_markdown`)
    // and marks grant-eligible `page.*` tools as `approval_required` without `use_focused`.
    let ext_transport = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::External {
            client_id: "parity-external".into(),
        },
    )
    .expect("connect external");
    let ext_mcp = McpServer::new(ext_transport);
    let (ext_resps, _, _) = run_batch(
        &ext_mcp,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "page.eval", "arguments": { "expression": "1+1" } }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "workflow.run", "arguments": { "script": "return 1" } }
            }),
        ],
    );
    let ext_tools: std::collections::BTreeMap<&str, &Value> = ext_resps[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();

    for spec in &automation_specs {
        if spec.authority == AuthorityRequirement::OwnerOnly {
            assert!(
                !ext_tools.contains_key(spec.id.as_str()),
                "owner-only automation tool '{}' must NOT be visible to external client",
                spec.id
            );
        } else {
            let tool = ext_tools.get(spec.id.as_str()).unwrap_or_else(|| {
                panic!(
                    "grant-eligible automation tool '{}' should appear for external client",
                    spec.id
                );
            });
            assert_eq!(
                tool["_meta"]["omasium"]["access"],
                json!("approval_required")
            );
            assert!(
                tool["inputSchema"]["properties"]
                    .get("use_focused")
                    .is_none(),
                "external tool '{}' must not advertise use_focused",
                spec.id
            );
        }
    }

    // Direct external calls to `page.eval` and `workflow.run` fail closed with EXIT_DENIED.
    for resp in [&ext_resps[2], &ext_resps[3]] {
        assert_eq!(resp["result"]["isError"], json!(true));
        assert_eq!(
            resp["result"]["structuredContent"]["exit_code"],
            json!(EXIT_DENIED)
        );
    }
}

#[test]
fn mcp_shell_ui_tree_owner_succeeds_and_external_is_hidden_and_denied() {
    let TestBrokerFixture {
        tmp: _tmp,
        server: broker_server,
        shared: _shared,
        pairing_id: _pairing_id,
        owner_token,
    } = start_test_broker();
    let owner_transport = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::Owner { token: owner_token },
    )
    .expect("connect owner");
    let owner_mcp = McpServer::new(owner_transport);

    let (owner_resps, _, _) = run_batch(
        &owner_mcp,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": MCP_PROTOCOL_LATEST } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "window.open", "arguments": {} }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "shell.ui_tree", "arguments": { "use_focused": true } }
            }),
        ],
    );
    let owner_tools = owner_resps[1]["result"]["tools"].as_array().unwrap();
    let ui_tree_tool = owner_tools
        .iter()
        .find(|t| t["name"] == "shell.ui_tree")
        .expect("owner MCP tools/list must include shell.ui_tree");
    assert_eq!(ui_tree_tool["annotations"]["readOnlyHint"], json!(true));
    assert_eq!(ui_tree_tool["_meta"]["omasium"]["access"], json!("granted"));

    let call_result = &owner_resps[3]["result"];
    assert_eq!(call_result["isError"], json!(false));
    assert_eq!(
        call_result["structuredContent"]["result"]["schema_version"],
        json!(1)
    );
    assert_eq!(
        call_result["structuredContent"]["result"]["root"]["id"],
        json!("window-root")
    );

    // External client must neither see `shell.ui_tree` in `tools/list` nor be able to invoke it.
    let ext_transport = UnixBrokerTransport::connect(
        broker_server.socket_path(),
        ClientHandshake::External {
            client_id: "mcp-chrome-tree-external".into(),
        },
    )
    .expect("connect external");
    let ext_mcp = McpServer::new(ext_transport);
    let (ext_resps, _, _) = run_batch(
        &ext_mcp,
        &[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": MCP_PROTOCOL_LATEST } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "shell.ui_tree", "arguments": {} }
            }),
        ],
    );
    let ext_tools = ext_resps[1]["result"]["tools"].as_array().unwrap();
    assert!(
        !ext_tools.iter().any(|t| t["name"] == "shell.ui_tree"),
        "external MCP tools/list must hide owner-only shell.ui_tree"
    );
    assert_eq!(ext_resps[2]["result"]["isError"], json!(true));
    assert_eq!(
        ext_resps[2]["result"]["structuredContent"]["exit_code"],
        json!(EXIT_DENIED)
    );
    drop(ext_mcp);
    drop(owner_mcp);
    broker_server.shutdown();
}
