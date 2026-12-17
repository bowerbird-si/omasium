//! Optional external MCP stdio adapter for Omasium (`omasium-mcp`, Phase 9:
//! `BWB-1620`, `BWB-1621`, `BWB-1622`).
//!
//! Zero GPUI, zero Chromium/CEF dependencies: speaks pure-Rust line-delimited
//! JSON-RPC 2.0 (MCP `2025-06-18` / `2025-03-26` / `2024-11-05`) over arbitrary
//! `BufRead` + `Write` streams, derives tools dynamically from
//! `omasium_protocol::ActionCatalog`, and dispatches strictly through
//! `omasium-broker` with zero authority escalation, mid-flight cancellation,
//! human takeover / revocation sealing, and strict second-client isolation.

#![forbid(unsafe_code)]

pub mod catalog;
pub mod protocol;
pub mod server;
pub mod session;

use clap::Parser;
use omasium_broker::default_socket_path;
use omasium_protocol::{ActionCatalog, EXIT_INVALID_REQUEST, EXIT_OK, PROTOCOL_VERSION};
use serde_json::json;
use std::io::{BufRead, Write};
use std::path::PathBuf;

pub use catalog::{
    ToolAccess, ToolCallParamError, action_id_from_tool_name, action_spec_to_mcp_tool,
    build_action_request_from_tool_call, build_input_schema, catalog_resource_payload,
    is_hard_forbidden_for_external, is_tool_visible_for_caller, list_all_catalog_tools,
    list_tools_for_session, tool_access_for_session, tool_name_for_action,
};
pub use protocol::{
    CallToolParams, CallToolResult, CancelledParams, ClientInfo, ERR_INTERNAL_ERROR,
    ERR_INVALID_PARAMS, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE_ERROR,
    ERR_REQUEST_CANCELLED, ERR_RESOURCE_NOT_FOUND, ERR_SERVER_NOT_INITIALIZED,
    ERR_SESSION_TERMINATED, FrameReadError, InitializeParams, InitializeResult, JSONRPC_VERSION,
    JsonRpcError, JsonRpcId, JsonRpcIncoming, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    ListResourcesResult, ListToolsResult, MAX_LINE_BYTES, MCP_PROTOCOL_LATEST, McpResource,
    McpTool, RESOURCE_URI_CATALOG_ACTIONS, RESOURCE_URI_SESSION_CAPABILITIES, ReadResourceParams,
    ReadResourceResult, ResourceContent, ResourcesCapability, SERVER_NAME, SERVER_VERSION,
    SUPPORTED_MCP_VERSIONS, ServerCapabilities, ServerInfo, ToolAnnotations, ToolContent,
    ToolsCapability, action_response_to_tool_result, interrupted_tool_result,
    negotiate_protocol_version, parse_incoming_line, read_frame_line, write_jsonrpc_message,
};
pub use server::{McpServer, SessionExit, offline_external_capabilities};
pub use session::{
    BrokerTransport, CancelToken, InProcessBrokerTransport, SessionHandle, SessionMetrics,
    SessionTerminationReason, SharedOutputBuffer, TokenResolutionError, UnixBrokerTransport,
    detect_terminal_revocation, resolve_handshake, resolve_handshake_with_env,
};

/// Lightweight zero-GPUI/CEF external MCP stdio adapter for Omasium.
///
/// Defaults to an unprivileged `ExternalClient` session. Owner, OrganizeGrant,
/// or Loan authority can ONLY be established by presenting a valid broker-issued
/// bearer token via `--token` or `$OMASIUM_TOKEN` — never via a CLI flag.
#[derive(Debug, Parser)]
#[command(
    name = "omasium-mcp",
    version,
    about = "Optional external MCP stdio adapter over Omasium's ActionCatalog and broker IPC"
)]
pub struct Cli {
    /// Unix domain socket path (defaults to $OMASIUM_SOCKET or $XDG_RUNTIME_DIR/omasium/broker.sock).
    #[arg(long)]
    pub socket: Option<PathBuf>,

    /// Optional broker-issued bearer token source: readable file path (`file:<path>` or `<path>`)
    /// or environment variable (`env:<VAR>` or `<VAR>`). Falls back to $OMASIUM_TOKEN or
    /// $OMASIUM_SESSION_TOKEN. Never logged to stdout or stderr.
    #[arg(long, value_name = "PATH_OR_ENV")]
    pub token: Option<String>,

    /// Client identifier advertised when connecting as an unprivileged ExternalClient.
    #[arg(long, default_value = "omasium-mcp")]
    pub client_id: String,

    /// Print the generated MCP tools JSON schema derived from ActionCatalog and exit
    /// without requiring a running browser.
    #[arg(long)]
    pub print_tools: bool,
}

/// Resolve the effective broker socket path from CLI flag, `$OMASIUM_SOCKET`, or default.
#[must_use]
pub fn resolve_socket_path(explicit: Option<&PathBuf>) -> PathBuf {
    explicit
        .cloned()
        .or_else(|| {
            std::env::var_os("OMASIUM_SOCKET")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(default_socket_path)
}

/// Execute a parsed [`Cli`] command over `stdin`, `stdout`, and `stderr`.
///
/// Returns a canonical `omasium-protocol` process exit code. Never logs bearer
/// token values to either `stdout` or `stderr`.
pub fn execute<R, W, E>(cli: Cli, stdin: R, mut stdout: W, stderr: &mut E) -> i32
where
    R: BufRead,
    W: Write + Send + 'static,
    E: Write,
{
    if cli.print_tools {
        let tools = list_all_catalog_tools(ActionCatalog::standard());
        let payload = json!({
            "protocol_version": PROTOCOL_VERSION,
            "server": SERVER_NAME,
            "server_version": SERVER_VERSION,
            "count": tools.len(),
            "tools": tools,
        });
        return match serde_json::to_string_pretty(&payload) {
            Ok(encoded) => {
                if writeln!(stdout, "{encoded}").is_ok() && stdout.flush().is_ok() {
                    EXIT_OK
                } else {
                    EXIT_INVALID_REQUEST
                }
            }
            Err(err) => {
                let _ = writeln!(
                    stderr,
                    "omasium-mcp: failed to serialize tool schema: {err}"
                );
                EXIT_INVALID_REQUEST
            }
        };
    }

    let handshake = match resolve_handshake(cli.token.as_deref(), &cli.client_id) {
        Ok(hs) => hs,
        Err(err) => {
            let _ = writeln!(stderr, "omasium-mcp: token configuration error: {err}");
            return EXIT_INVALID_REQUEST;
        }
    };

    let socket_path = resolve_socket_path(cli.socket.as_ref());
    let transport = match UnixBrokerTransport::connect(&socket_path, handshake) {
        Ok(t) => t,
        Err(err) => {
            let _ = writeln!(
                stderr,
                "omasium-mcp: failed to connect to broker at {}: {err}",
                socket_path.display()
            );
            return err.to_action_status().exit_code();
        }
    };

    let server = McpServer::new(transport);
    match server.run_io(stdin, stdout, stderr) {
        Ok(SessionExit::Eof) => EXIT_OK,
        Ok(SessionExit::Terminated(reason)) => {
            let _ = writeln!(
                stderr,
                "omasium-mcp: session terminated [{}]: {}",
                reason.code(),
                reason.message()
            );
            reason.status().exit_code()
        }
        Err(err) => {
            let _ = writeln!(stderr, "omasium-mcp: stdio server error: {err}");
            EXIT_INVALID_REQUEST
        }
    }
}
