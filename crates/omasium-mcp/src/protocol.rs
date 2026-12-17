//! Pure-Rust JSON-RPC 2.0 and MCP stdio framing and wire message types
//! (`docs/cli.md`, `docs/plan.md`).
//!
//! Operates over arbitrary [`std::io::BufRead`] and [`std::io::Write`] streams
//! using newline-delimited JSON without any graphics or Chromium dependencies.

use omasium_broker::MAX_FRAME_BYTES;
use omasium_protocol::{ActionResponse, ActionStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::fmt;
use std::io::{self, BufRead, Write};
use thiserror::Error;

/// Canonical JSON-RPC version string required on every message.
pub const JSONRPC_VERSION: &str = "2.0";

/// Latest MCP protocol revision implemented by this adapter.
pub const MCP_PROTOCOL_LATEST: &str = "2025-06-18";

/// MCP protocol revisions supported during `initialize` negotiation (newest first).
pub const SUPPORTED_MCP_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// MCP server name advertised in `initialize.result.serverInfo.name`.
pub const SERVER_NAME: &str = "omasium-mcp";

/// MCP server version advertised in `initialize.result.serverInfo.version`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum bytes permitted in a single incoming or outgoing JSON-RPC stdio line.
pub const MAX_LINE_BYTES: usize = MAX_FRAME_BYTES;

/// Standard JSON-RPC 2.0 Parse Error.
pub const ERR_PARSE_ERROR: i64 = -32700;
/// Standard JSON-RPC 2.0 Invalid Request.
pub const ERR_INVALID_REQUEST: i64 = -32600;
/// Standard JSON-RPC 2.0 Method Not Found.
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
/// Standard JSON-RPC 2.0 Invalid Params.
pub const ERR_INVALID_PARAMS: i64 = -32602;
/// Standard JSON-RPC 2.0 Internal Error.
pub const ERR_INTERNAL_ERROR: i64 = -32603;
/// MCP server error: request arrived before `initialize` completed.
pub const ERR_SERVER_NOT_INITIALIZED: i64 = -32000;
/// MCP server error: request was cancelled mid-flight.
pub const ERR_REQUEST_CANCELLED: i64 = -32001;
/// Standard MCP error: requested resource URI does not exist or is out of scope.
pub const ERR_RESOURCE_NOT_FOUND: i64 = -32002;
/// MCP server error: session was taken over or revoked by the browser owner.
pub const ERR_SESSION_TERMINATED: i64 = -32003;

/// Read-only MCP resource URI exposing the session-scoped action catalog.
pub const RESOURCE_URI_CATALOG_ACTIONS: &str = "omasium://catalog/actions";

/// Read-only MCP resource URI exposing this session's engine and authority capabilities.
pub const RESOURCE_URI_SESSION_CAPABILITIES: &str = "omasium://session/capabilities";

/// Errors returned while reading a line-delimited JSON-RPC frame from a stream.
#[derive(Debug, Error)]
pub enum FrameReadError {
    #[error("I/O error reading MCP stdio stream: {0}")]
    Io(#[from] io::Error),
    #[error("JSON-RPC frame exceeds maximum allowed size ({max} bytes)")]
    FrameTooLarge { max: usize },
    #[error("JSON-RPC frame is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),
}

/// JSON-RPC 2.0 / MCP request identifier (non-null string or integer).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    String(String),
    Integer(i64),
}

impl fmt::Display for JsonRpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(s) => f.write_str(s),
            Self::Integer(n) => write!(f, "{n}"),
        }
    }
}

/// Validated incoming JSON-RPC 2.0 request expecting a response.
#[derive(Clone, Debug, PartialEq)]
pub struct JsonRpcRequest {
    pub id: JsonRpcId,
    pub method: String,
    pub params: Option<Value>,
}

/// Validated incoming JSON-RPC 2.0 notification (must never receive a response).
#[derive(Clone, Debug, PartialEq)]
pub struct JsonRpcNotification {
    pub method: String,
    pub params: Option<Value>,
}

/// Decoded incoming JSON-RPC 2.0 message.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonRpcIncoming {
    Request(JsonRpcRequest),
    Notification(JsonRpcNotification),
}

/// Structured JSON-RPC 2.0 error object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Outgoing JSON-RPC 2.0 response envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<JsonRpcId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// Construct a successful JSON-RPC 2.0 response for `id`.
    #[must_use]
    pub fn ok(id: JsonRpcId, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    /// Construct a JSON-RPC 2.0 error response.
    #[must_use]
    pub fn err(
        id: Option<JsonRpcId>,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

/// Read one bounded newline-delimited UTF-8 line from `reader`.
///
/// Returns `Ok(None)` at clean EOF with zero unread bytes. Strips a trailing `\r`
/// if present. Rejects lines exceeding [`MAX_LINE_BYTES`].
pub fn read_frame_line<R: BufRead>(reader: &mut R) -> Result<Option<String>, FrameReadError> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    let mut oversized = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if total == 0 && !oversized {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if oversized || total + pos + 1 > MAX_LINE_BYTES {
                reader.consume(pos + 1);
                return Err(FrameReadError::FrameTooLarge {
                    max: MAX_LINE_BYTES,
                });
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let chunk_len = available.len();
        if oversized || total + chunk_len > MAX_LINE_BYTES {
            oversized = true;
            buf.clear();
            reader.consume(chunk_len);
            continue;
        }
        buf.extend_from_slice(available);
        total += chunk_len;
        reader.consume(chunk_len);
    }

    if oversized {
        return Err(FrameReadError::FrameTooLarge {
            max: MAX_LINE_BYTES,
        });
    }

    if buf.ends_with(b"\r") {
        buf.pop();
    }
    Ok(Some(String::from_utf8(buf)?))
}

/// Serialize a JSON-RPC message as a single newline-delimited line and flush.
pub fn write_jsonrpc_message<W: Write, T: Serialize>(
    writer: &mut W,
    message: &T,
) -> io::Result<()> {
    let encoded = serde_json::to_string(message)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if encoded.len() + 1 > MAX_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("outgoing JSON-RPC frame exceeds {MAX_LINE_BYTES} bytes"),
        ));
    }
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

/// Parse and validate one JSON-RPC 2.0 line into either a request or notification.
///
/// On malformed JSON or protocol violation, returns the exact JSON-RPC error
/// response to write back to the caller.
pub fn parse_incoming_line(line: &str) -> Result<JsonRpcIncoming, Box<JsonRpcResponse>> {
    let value: Value = serde_json::from_str(line).map_err(|err| {
        Box::new(JsonRpcResponse::err(
            None,
            ERR_PARSE_ERROR,
            format!("invalid JSON: {err}"),
            None,
        ))
    })?;

    let Some(obj) = value.as_object() else {
        return Err(Box::new(JsonRpcResponse::err(
            None,
            ERR_INVALID_REQUEST,
            "JSON-RPC message must be a JSON object (batch arrays are not supported)",
            None,
        )));
    };

    let parsed_id = match obj.get("id") {
        None => None,
        Some(Value::String(s)) => Some(JsonRpcId::String(s.clone())),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => Some(JsonRpcId::Integer(i)),
            None => {
                return Err(Box::new(JsonRpcResponse::err(
                    None,
                    ERR_INVALID_REQUEST,
                    "JSON-RPC 'id' must be a string or integer",
                    None,
                )));
            }
        },
        Some(_) => {
            return Err(Box::new(JsonRpcResponse::err(
                None,
                ERR_INVALID_REQUEST,
                "JSON-RPC 'id' must be a non-null string or integer",
                None,
            )));
        }
    };

    if obj.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
        return Err(Box::new(JsonRpcResponse::err(
            parsed_id,
            ERR_INVALID_REQUEST,
            "missing or invalid 'jsonrpc' field (expected \"2.0\")",
            None,
        )));
    }

    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Err(Box::new(JsonRpcResponse::err(
            parsed_id,
            ERR_INVALID_REQUEST,
            "missing or non-string 'method' field",
            None,
        )));
    };
    if method.is_empty() {
        return Err(Box::new(JsonRpcResponse::err(
            parsed_id,
            ERR_INVALID_REQUEST,
            "'method' cannot be empty",
            None,
        )));
    }

    let params = match obj.get("params") {
        None | Some(Value::Null) => None,
        Some(v @ (Value::Object(_) | Value::Array(_))) => Some(v.clone()),
        Some(_) => {
            return Err(Box::new(JsonRpcResponse::err(
                parsed_id,
                ERR_INVALID_PARAMS,
                "'params' must be a JSON object or array",
                None,
            )));
        }
    };

    match parsed_id {
        Some(id) => Ok(JsonRpcIncoming::Request(JsonRpcRequest {
            id,
            method: method.to_owned(),
            params,
        })),
        None => Ok(JsonRpcIncoming::Notification(JsonRpcNotification {
            method: method.to_owned(),
            params,
        })),
    }
}

/// Negotiate the MCP protocol version per the MCP lifecycle specification.
///
/// If the client requests a revision we support, echo it verbatim; otherwise
/// respond with our latest supported revision so the client can decide whether
/// to continue or disconnect.
#[must_use]
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested {
        for &supported in SUPPORTED_MCP_VERSIONS {
            if supported == req {
                return supported;
            }
        }
    }
    MCP_PROTOCOL_LATEST
}

// ---------------------------------------------------------------------------
// MCP Lifecycle, Tool, and Resource Wire Structures
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    #[serde(default)]
    pub protocol_version: Option<String>,
    #[serde(default)]
    pub capabilities: Value,
    #[serde(default)]
    pub client_info: Option<ClientInfo>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsCapability {
    pub list_changed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourcesCapability {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    pub tools: ToolsCapability,
    pub resources: ResourcesCapability,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
    pub server_info: ServerInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelledParams {
    pub request_id: JsonRpcId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Optional MCP tool behavior annotations.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// MCP tool definition dynamically derived from `omasium_protocol::ActionSpec`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    pub tools: Vec<McpTool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolParams {
    pub name: String,
    #[serde(default)]
    pub arguments: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ToolContent {
    Text { text: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    pub content: Vec<ToolContent>,
    pub structured_content: Value,
    pub is_error: bool,
}

/// Convert a canonical Omasium [`ActionResponse`] into an MCP [`CallToolResult`].
///
/// Preserves the exact Omasium status, exit code, structured error code,
/// `decision_id` (for pending human approval), request ID, target, result,
/// and emitted events without dropping or fabricating authority information.
#[must_use]
pub fn action_response_to_tool_result(resp: &ActionResponse) -> CallToolResult {
    let structured_content = serde_json::to_value(resp).unwrap_or_else(|_| {
        json!({
            "protocol_version": resp.protocol_version,
            "request_id": resp.request_id,
            "action": resp.action,
            "status": resp.status,
            "exit_code": resp.exit_code,
        })
    });
    let text = serde_json::to_string(&structured_content).unwrap_or_else(|_| "{}".to_owned());

    CallToolResult {
        content: vec![ToolContent::Text { text }],
        structured_content,
        is_error: resp.status != ActionStatus::Ok,
    }
}

/// Build an MCP [`CallToolResult`] representing an interrupted or terminated
/// tool invocation (e.g. human takeover or session revocation).
#[must_use]
pub fn interrupted_tool_result(
    request_id: &str,
    action: &str,
    status: ActionStatus,
    error_code: &str,
    message: &str,
) -> CallToolResult {
    let mut obj = Map::new();
    obj.insert(
        "protocol_version".to_owned(),
        json!(omasium_protocol::PROTOCOL_VERSION),
    );
    obj.insert("request_id".to_owned(), json!(request_id));
    obj.insert("action".to_owned(), json!(action));
    obj.insert("status".to_owned(), json!(status));
    obj.insert("exit_code".to_owned(), json!(status.exit_code()));
    obj.insert("interrupted".to_owned(), json!(true));
    obj.insert(
        "error".to_owned(),
        json!({
            "code": error_code,
            "message": message,
            "details": { "interrupted": true }
        }),
    );
    let structured_content = Value::Object(obj);
    let text = serde_json::to_string(&structured_content).unwrap_or_else(|_| "{}".to_owned());

    CallToolResult {
        content: vec![ToolContent::Text { text }],
        structured_content,
        is_error: true,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResource {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourcesResult {
    pub resources: Vec<McpResource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResourceParams {
    pub uri: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceContent {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResourceResult {
    pub contents: Vec<ResourceContent>,
}
