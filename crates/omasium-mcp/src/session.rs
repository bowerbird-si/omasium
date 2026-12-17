//! Session authentication, broker transport adapters, cooperative cancellation,
//! human takeover / revocation enforcement, and the atomic stdout output gate
//! (`docs/cli.md`, `BWB-1621`, `BWB-1622`).

use crate::protocol::{
    ERR_SESSION_TERMINATED, JsonRpcId, JsonRpcResponse, interrupted_tool_result,
    write_jsonrpc_message,
};
use omasium_broker::{
    BrokerClient, BrokerError, BrokerHost, CallerIdentity, CallerSummary, ClientHandshake,
    GrantToken, LoanToken, PairingToken,
};
use omasium_engine::Engine;
use omasium_protocol::{ActionRequest, ActionResponse, ActionStatus};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use thiserror::Error;

/// Errors returned while resolving a broker bearer token from `--token` or env.
///
/// Never includes raw token contents in `Display` or `Debug` output.
#[derive(Debug, Error)]
pub enum TokenResolutionError {
    #[error("environment variable '{0}' is unset or empty")]
    EnvVarMissing(String),
    #[error("failed to read token file '{path}': {source}")]
    FileReadFailed {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("token file '{0}' is empty")]
    EmptyTokenFile(String),
    #[error("token source was not found as a readable file or set environment variable")]
    SourceNotFound,
    #[error("external client_id cannot be empty")]
    EmptyClientId,
}

/// Resolve an explicit [`ClientHandshake`] from optional `--token <path-or-env>`
/// and `client_id` using process environment variables.
///
/// Guarantees:
/// - Defaults to unprivileged [`ClientHandshake::External`] when no token is provided.
/// - Owner authority is ONLY attempted when an explicit broker-issued token is supplied
///   and must still be verified by `omasium-broker` (never claimable via a CLI flag).
/// - Never logs or echoes raw token material in errors.
pub fn resolve_handshake(
    token_spec: Option<&str>,
    client_id: &str,
) -> Result<ClientHandshake, TokenResolutionError> {
    resolve_handshake_with_env(token_spec, client_id, |var| std::env::var(var).ok())
}

/// Deterministic variant of [`resolve_handshake`] accepting an injectable env lookup.
pub fn resolve_handshake_with_env<F>(
    token_spec: Option<&str>,
    client_id: &str,
    env_lookup: F,
) -> Result<ClientHandshake, TokenResolutionError>
where
    F: Fn(&str) -> Option<String>,
{
    let raw_token = match token_spec {
        Some(spec) => Some(load_token_spec(spec, &env_lookup)?),
        None => env_lookup("OMASIUM_TOKEN")
            .filter(|v| !v.trim().is_empty())
            .or_else(|| env_lookup("OMASIUM_SESSION_TOKEN").filter(|v| !v.trim().is_empty()))
            .map(|v| v.trim().to_owned()),
    };

    match raw_token {
        Some(secret) if secret.starts_with("omag_") => Ok(ClientHandshake::OrganizeGrant {
            token: GrantToken::from_raw(secret),
        }),
        Some(secret) if secret.starts_with("omal_") => Ok(ClientHandshake::Loan {
            token: LoanToken::from_raw(secret),
        }),
        Some(secret) => Ok(ClientHandshake::Owner {
            token: PairingToken::from_raw(secret),
        }),
        None => {
            let clean_id = client_id.trim();
            if clean_id.is_empty() {
                return Err(TokenResolutionError::EmptyClientId);
            }
            Ok(ClientHandshake::External {
                client_id: clean_id.to_owned(),
            })
        }
    }
}

fn load_token_spec<F>(spec: &str, env_lookup: &F) -> Result<String, TokenResolutionError>
where
    F: Fn(&str) -> Option<String>,
{
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(TokenResolutionError::SourceNotFound);
    }

    if let Some(var_name) = trimmed.strip_prefix("env:") {
        let var = var_name.trim();
        if var.is_empty() {
            return Err(TokenResolutionError::SourceNotFound);
        }
        return env_lookup(var)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| TokenResolutionError::EnvVarMissing(var.to_owned()));
    }

    if let Some(file_path) = trimmed.strip_prefix("file:") {
        return read_token_file(Path::new(file_path.trim()));
    }

    let as_path = Path::new(trimmed);
    if as_path.is_file() {
        return read_token_file(as_path);
    }

    if looks_like_env_var_name(trimmed) {
        if let Some(val) = env_lookup(trimmed)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
        {
            return Ok(val);
        }
        return Err(TokenResolutionError::EnvVarMissing(trimmed.to_owned()));
    }

    if trimmed.starts_with("omap_") || trimmed.starts_with("omag_") || trimmed.starts_with("omal_")
    {
        return Ok(trimmed.to_owned());
    }

    Err(TokenResolutionError::SourceNotFound)
}

fn read_token_file(path: &Path) -> Result<String, TokenResolutionError> {
    let contents =
        fs::read_to_string(path).map_err(|source| TokenResolutionError::FileReadFailed {
            path: path.display().to_string(),
            source,
        })?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return Err(TokenResolutionError::EmptyTokenFile(
            path.display().to_string(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn looks_like_env_var_name(raw: &str) -> bool {
    !raw.is_empty()
        && raw
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && raw
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

// ---------------------------------------------------------------------------
// Cooperative Cancellation Token (zero busy-wait)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CancelInner {
    cancelled: AtomicBool,
    reason: Mutex<Option<String>>,
    cv: Condvar,
}

/// Thread-safe cooperative cancellation token shared between the MCP control
/// plane, deadline watchers, takeover handles, and active broker calls.
#[derive(Clone, Debug)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancelInner {
                cancelled: AtomicBool::new(false),
                reason: Mutex::new(None),
                cv: Condvar::new(),
            }),
        }
    }

    /// Signal cancellation and wake all waiters immediately.
    pub fn cancel(&self, reason: impl Into<String>) {
        let mut guard = self
            .inner
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            *guard = Some(reason.into());
        }
        self.inner.cv.notify_all();
    }

    /// Lock-free check for whether cancellation has been signalled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// Return the recorded cancellation reason, if cancelled.
    #[must_use]
    pub fn reason(&self) -> Option<String> {
        self.inner
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Block cleanly until cancelled.
    pub fn wait_cancelled(&self) {
        let mut guard = self
            .inner
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !self.inner.cancelled.load(Ordering::SeqCst) {
            guard = self
                .inner
                .cv
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Block cleanly until cancelled or `timeout` elapses.
    ///
    /// Returns `true` if cancelled before `timeout`, or `false` on timeout.
    #[must_use]
    pub fn wait_cancelled_timeout(&self, timeout: Duration) -> bool {
        let mut guard = self
            .inner
            .reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.inner.cancelled.load(Ordering::SeqCst) {
            return true;
        }
        let deadline = std::time::Instant::now() + timeout;
        while !self.inner.cancelled.load(Ordering::SeqCst) {
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline - now;
            let (next_guard, wait_res) = self
                .inner
                .cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
            if wait_res.timed_out() && !self.inner.cancelled.load(Ordering::SeqCst) {
                return false;
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Broker Transport Abstraction (Unix socket `BrokerClient` + in-process `BrokerHost`)
// ---------------------------------------------------------------------------

/// Narrow broker transport boundary used by [`crate::McpServer`].
///
/// Every MCP tool call and live capability read routes strictly through this
/// trait into `omasium-broker`, preserving authority enforcement, request IDs,
/// deadlines, and cancellation with zero direct engine access.
pub trait BrokerTransport: Send + Sync + 'static {
    /// Non-secret caller identity bound once at connection/session creation.
    fn caller(&self) -> &CallerSummary;

    /// Dispatch one canonical [`ActionRequest`] to the broker.
    fn dispatch(
        &self,
        request: &ActionRequest,
        cancel: &CancelToken,
    ) -> Result<ActionResponse, BrokerError>;

    /// Notify the transport that an in-flight request was cancelled or interrupted.
    fn cancel_request(&self, _request_id: &str) {}

    /// Disconnect the underlying broker session permanently (never auto-reconnects).
    fn disconnect(&self) {}
}

/// Live Unix domain socket transport wrapping [`omasium_broker::BrokerClient`].
pub struct UnixBrokerTransport {
    caller: CallerSummary,
    client: Mutex<Option<BrokerClient>>,
    disconnected: AtomicBool,
}

impl UnixBrokerTransport {
    /// Connect to `socket_path` and authenticate once with `handshake`.
    pub fn connect(
        socket_path: impl AsRef<Path>,
        handshake: ClientHandshake,
    ) -> Result<Self, BrokerError> {
        let client = BrokerClient::connect(socket_path, handshake)?;
        Ok(Self::from_client(client))
    }

    /// Wrap an already-authenticated [`BrokerClient`].
    #[must_use]
    pub fn from_client(client: BrokerClient) -> Self {
        let caller = client.caller().clone();
        Self {
            caller,
            client: Mutex::new(Some(client)),
            disconnected: AtomicBool::new(false),
        }
    }
}

impl BrokerTransport for UnixBrokerTransport {
    fn caller(&self) -> &CallerSummary {
        &self.caller
    }

    fn dispatch(
        &self,
        request: &ActionRequest,
        cancel: &CancelToken,
    ) -> Result<ActionResponse, BrokerError> {
        if self.disconnected.load(Ordering::SeqCst) || cancel.is_cancelled() {
            return Err(BrokerError::Disconnected);
        }
        let mut guard = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.disconnected.load(Ordering::SeqCst) || cancel.is_cancelled() {
            return Err(BrokerError::Disconnected);
        }
        let Some(client) = guard.as_mut() else {
            return Err(BrokerError::Disconnected);
        };
        let res = client.send(request);
        // Clear any per-request timeout so subsequent requests on the socket do not inherit it.
        if request.timeout_ms.is_some() {
            let _ = client.set_read_timeout(None);
        }
        res
    }

    fn disconnect(&self) {
        self.disconnected.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.client.try_lock() {
            guard.take();
        }
    }
}

/// Deterministic in-process transport wrapping a shared [`BrokerHost`].
///
/// Authenticates once at construction and binds to that single verified
/// [`CallerIdentity`] for the lifetime of the MCP session.
pub struct InProcessBrokerTransport<E: Engine + Send + 'static> {
    host: Arc<Mutex<BrokerHost<E>>>,
    identity: CallerIdentity,
    caller: CallerSummary,
    disconnected: AtomicBool,
}

impl<E: Engine + Send + 'static> InProcessBrokerTransport<E> {
    /// Authenticate a fresh session against `host` using `handshake`.
    pub fn authenticate(
        host: Arc<Mutex<BrokerHost<E>>>,
        handshake: &ClientHandshake,
    ) -> Result<Self, BrokerError> {
        let identity = {
            let mut guard = host
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.authenticate(handshake)?
        };
        let caller = identity.summary();
        Ok(Self {
            host,
            identity,
            caller,
            disconnected: AtomicBool::new(false),
        })
    }

    /// Return the bound [`CallerIdentity`].
    #[must_use]
    pub fn identity(&self) -> &CallerIdentity {
        &self.identity
    }
}

impl<E: Engine + Send + 'static> BrokerTransport for InProcessBrokerTransport<E> {
    fn caller(&self) -> &CallerSummary {
        &self.caller
    }

    fn dispatch(
        &self,
        request: &ActionRequest,
        cancel: &CancelToken,
    ) -> Result<ActionResponse, BrokerError> {
        if self.disconnected.load(Ordering::SeqCst) || cancel.is_cancelled() {
            return Err(BrokerError::Disconnected);
        }
        let mut guard = self
            .host
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.disconnected.load(Ordering::SeqCst) || cancel.is_cancelled() {
            return Err(BrokerError::Disconnected);
        }
        Ok(guard.dispatch(&self.identity, request))
    }

    fn disconnect(&self) {
        self.disconnected.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Terminal Revocation Detection, Metrics & Atomic Output Gate
// ---------------------------------------------------------------------------

/// Terminal reason that permanently ended and sealed an MCP session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionTerminationReason {
    /// Human owner took over control of the tab/session.
    HumanTakeover { reason: String },
    /// Broker revoked the session, pairing, grant, or loan token.
    SessionRevoked { code: String, reason: String },
    /// Underlying broker transport disconnected.
    TransportDisconnected { reason: String },
}

impl SessionTerminationReason {
    #[must_use]
    pub fn code(&self) -> &str {
        match self {
            Self::HumanTakeover { .. } => "session_taken_over",
            Self::SessionRevoked { code, .. } => code.as_str(),
            Self::TransportDisconnected { .. } => "broker_disconnected",
        }
    }

    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::HumanTakeover { reason }
            | Self::SessionRevoked { reason, .. }
            | Self::TransportDisconnected { reason } => reason.as_str(),
        }
    }

    #[must_use]
    pub const fn status(&self) -> ActionStatus {
        match self {
            Self::HumanTakeover { .. } | Self::TransportDisconnected { .. } => {
                ActionStatus::Disconnected
            }
            Self::SessionRevoked { .. } => ActionStatus::Denied,
        }
    }
}

/// Detect whether a broker [`ActionResponse`] indicates terminal revocation of
/// this session's identity (as distinct from an ordinary denied action or a
/// temporary Private Step suspension).
#[must_use]
pub fn detect_terminal_revocation(resp: &ActionResponse) -> Option<SessionTerminationReason> {
    if resp.status != ActionStatus::Denied {
        return None;
    }
    let err = resp.error.as_ref()?;
    match err.code.as_str() {
        "session_revoked" | "pairing_revoked" | "grant_revoked" | "loan_revoked_or_expired" => {
            Some(SessionTerminationReason::SessionRevoked {
                code: err.code.clone(),
                reason: err.message.clone(),
            })
        }
        _ => None,
    }
}

/// Observable counters for auditing cancellation, takeover, and late-result drops.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionMetrics {
    pub dispatched_requests: u64,
    pub cancelled_requests: u64,
    pub timed_out_requests: u64,
    pub dropped_late_results: u64,
    pub suppressed_post_termination_requests: u64,
    pub emitted_responses: u64,
}

#[derive(Clone, Debug)]
pub(crate) enum ActiveRequestKind {
    ToolCall { action_name: String },
    Other,
}

#[derive(Debug)]
struct ActiveRequestEntry {
    jsonrpc_id: JsonRpcId,
    action_request_id: String,
    kind: ActiveRequestKind,
    cancel: CancelToken,
    done: CancelToken,
}

struct GateInner {
    writer: Option<Box<dyn Write + Send>>,
    sealed: bool,
    terminated: Option<SessionTerminationReason>,
    active: BTreeMap<JsonRpcId, ActiveRequestEntry>,
    metrics: SessionMetrics,
}

impl fmt::Debug for GateInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GateInner")
            .field("writer_attached", &self.writer.is_some())
            .field("sealed", &self.sealed)
            .field("terminated", &self.terminated)
            .field("active_count", &self.active.len())
            .field("metrics", &self.metrics)
            .finish()
    }
}

/// Synchronized output gate and active-request table enforcing:
/// - At-most-one response per JSON-RPC request ID.
/// - Immediate drop of late results after cancellation, timeout, or takeover.
/// - Permanent output seal (plus immediate stdout writer drop) on takeover or revocation.
pub(crate) struct SessionGate {
    inner: Mutex<GateInner>,
    terminated_flag: AtomicBool,
}

pub(crate) enum RegisterOutcome {
    Registered {
        cancel: CancelToken,
        done: CancelToken,
    },
    Terminated,
    DuplicateId,
}

impl SessionGate {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(GateInner {
                writer: None,
                sealed: false,
                terminated: None,
                active: BTreeMap::new(),
                metrics: SessionMetrics::default(),
            }),
            terminated_flag: AtomicBool::new(false),
        }
    }

    pub(crate) fn attach_writer(&self, writer: Box<dyn Write + Send>) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.sealed || guard.terminated.is_some() {
            // Already taken over / revoked before `run()` even started -> drop writer immediately.
            drop(writer);
            return false;
        }
        guard.writer = Some(writer);
        true
    }

    pub(crate) fn detach_writer(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.writer.take();
    }

    pub(crate) fn is_terminated(&self) -> bool {
        self.terminated_flag.load(Ordering::SeqCst)
    }

    pub(crate) fn termination_reason(&self) -> Option<SessionTerminationReason> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .terminated
            .clone()
    }

    pub(crate) fn metrics(&self) -> SessionMetrics {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .metrics
            .clone()
    }

    pub(crate) fn active_request_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .len()
    }

    pub(crate) fn record_suppressed_request(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.metrics.suppressed_post_termination_requests += 1;
    }

    pub(crate) fn register_request(
        &self,
        jsonrpc_id: JsonRpcId,
        action_request_id: String,
        kind: ActiveRequestKind,
    ) -> RegisterOutcome {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.sealed || guard.terminated.is_some() {
            guard.metrics.suppressed_post_termination_requests += 1;
            return RegisterOutcome::Terminated;
        }
        if guard.active.contains_key(&jsonrpc_id) {
            return RegisterOutcome::DuplicateId;
        }
        let cancel = CancelToken::new();
        let done = CancelToken::new();
        guard.metrics.dispatched_requests += 1;
        guard.active.insert(
            jsonrpc_id.clone(),
            ActiveRequestEntry {
                jsonrpc_id,
                action_request_id,
                kind,
                cancel: cancel.clone(),
                done: done.clone(),
            },
        );
        RegisterOutcome::Registered { cancel, done }
    }

    /// Cancel one specific request (`notifications/cancelled`) without ending the session.
    ///
    /// Returns the broker `action_request_id` if the request was active.
    pub(crate) fn cancel_request(&self, jsonrpc_id: &JsonRpcId, reason: &str) -> Option<String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.active.remove(jsonrpc_id)?;
        entry.cancel.cancel(reason);
        entry.done.cancel("cancelled");
        guard.metrics.cancelled_requests += 1;
        Some(entry.action_request_id)
    }

    /// Complete an in-flight request by writing `response` atomically iff the
    /// request is still active and the output gate is not sealed.
    ///
    /// Returns `(emitted, cancelled_ids_from_terminal_seal)`.
    pub(crate) fn complete_request(
        &self,
        jsonrpc_id: &JsonRpcId,
        response: &JsonRpcResponse,
        terminal: Option<SessionTerminationReason>,
    ) -> (bool, Vec<String>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = guard.active.remove(jsonrpc_id) else {
            guard.metrics.dropped_late_results += 1;
            return (false, Vec::new());
        };
        entry.done.cancel("completed");

        if guard.sealed {
            guard.metrics.dropped_late_results += 1;
            return (false, Vec::new());
        }

        let emitted = Self::write_locked(&mut guard, response);

        let mut cancelled_ids = Vec::new();
        if let Some(reason) = terminal {
            self.terminated_flag.store(true, Ordering::SeqCst);
            cancelled_ids = Self::seal_locked(&mut guard, reason, false);
        }
        (emitted, cancelled_ids)
    }

    /// Trigger a per-request timeout if `jsonrpc_id` is still active.
    ///
    /// Returns `Some(action_request_id)` if this call actually timed out the request.
    pub(crate) fn timeout_request(
        &self,
        jsonrpc_id: &JsonRpcId,
        response: &JsonRpcResponse,
    ) -> Option<String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.sealed {
            return None;
        }
        let entry = guard.active.remove(jsonrpc_id)?;
        entry.cancel.cancel("request deadline exceeded");
        entry.done.cancel("timed_out");
        guard.metrics.timed_out_requests += 1;
        let _ = Self::write_locked(&mut guard, response);
        Some(entry.action_request_id)
    }

    /// Emit a control-plane JSON-RPC response (`initialize`, `ping`, protocol errors)
    /// iff the gate has not been sealed.
    pub(crate) fn send_control_response(&self, response: &JsonRpcResponse) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.sealed || guard.terminated.is_some() {
            guard.metrics.suppressed_post_termination_requests += 1;
            return false;
        }
        Self::write_locked(&mut guard, response)
    }

    /// Immediately interrupt all active requests, emit a single clean interruption
    /// response for each in-flight request, permanently seal stdout, and drop the writer.
    pub(crate) fn terminate_and_seal(&self, reason: SessionTerminationReason) -> Vec<String> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.sealed || guard.terminated.is_some() {
            return Vec::new();
        }
        self.terminated_flag.store(true, Ordering::SeqCst);
        Self::seal_locked(&mut guard, reason, true)
    }

    fn write_locked(guard: &mut GateInner, response: &JsonRpcResponse) -> bool {
        let Some(writer) = guard.writer.as_mut() else {
            return false;
        };
        if write_jsonrpc_message(writer, response).is_ok() {
            guard.metrics.emitted_responses += 1;
            true
        } else {
            false
        }
    }

    fn seal_locked(
        guard: &mut GateInner,
        reason: SessionTerminationReason,
        emit_interruptions: bool,
    ) -> Vec<String> {
        let drained: Vec<ActiveRequestEntry> =
            std::mem::take(&mut guard.active).into_values().collect();
        let mut cancelled_ids = Vec::with_capacity(drained.len());

        for entry in drained {
            entry.cancel.cancel(reason.message());
            entry.done.cancel("terminated");
            cancelled_ids.push(entry.action_request_id.clone());

            if emit_interruptions && !guard.sealed {
                let interrupt_resp = match entry.kind {
                    ActiveRequestKind::ToolCall { action_name } => {
                        let tool_res = interrupted_tool_result(
                            &entry.action_request_id,
                            &action_name,
                            reason.status(),
                            reason.code(),
                            reason.message(),
                        );
                        JsonRpcResponse::ok(
                            entry.jsonrpc_id,
                            serde_json::to_value(tool_res).expect("CallToolResult serializes"),
                        )
                    }
                    ActiveRequestKind::Other => JsonRpcResponse::err(
                        Some(entry.jsonrpc_id),
                        ERR_SESSION_TERMINATED,
                        reason.message(),
                        Some(json!({
                            "code": reason.code(),
                            "status": reason.status(),
                            "exit_code": reason.status().exit_code(),
                            "interrupted": true,
                        })),
                    ),
                };
                let _ = Self::write_locked(guard, &interrupt_resp);
            }
        }

        guard.terminated = Some(reason);
        guard.sealed = true;
        // Drop the writer immediately so downstream pipes observe EOF and zero
        // further bytes can ever be emitted to the taken-over client.
        guard.writer.take();
        cancelled_ids
    }
}

/// Cloneable control handle bound to ONE [`crate::McpServer`] instance.
///
/// Allows trusted browser supervision logic (or tests) to inspect session identity,
/// audit cancellation/drop metrics, and trigger immediate human takeover or session
/// revocation without affecting any other MCP client session.
#[derive(Clone)]
pub struct SessionHandle {
    caller: CallerSummary,
    gate: Arc<SessionGate>,
    transport: Arc<dyn BrokerTransport>,
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle")
            .field("caller", &self.caller)
            .field("terminated", &self.is_terminated())
            .field("metrics", &self.metrics())
            .finish()
    }
}

impl SessionHandle {
    pub(crate) fn new(
        caller: CallerSummary,
        gate: Arc<SessionGate>,
        transport: Arc<dyn BrokerTransport>,
    ) -> Self {
        Self {
            caller,
            gate,
            transport,
        }
    }

    /// Return the authenticated caller summary for this MCP session.
    #[must_use]
    pub fn caller(&self) -> &CallerSummary {
        &self.caller
    }

    /// Whether this session has been permanently terminated (takeover/revoked/disconnected).
    #[must_use]
    pub fn is_terminated(&self) -> bool {
        self.gate.is_terminated()
    }

    /// Return the recorded termination reason, if terminated.
    #[must_use]
    pub fn termination_reason(&self) -> Option<SessionTerminationReason> {
        self.gate.termination_reason()
    }

    /// Snapshot of session request/cancellation/drop metrics.
    #[must_use]
    pub fn metrics(&self) -> SessionMetrics {
        self.gate.metrics()
    }

    /// Number of requests currently in-flight on this session.
    #[must_use]
    pub fn active_request_count(&self) -> usize {
        self.gate.active_request_count()
    }

    /// Trigger immediate human takeover on this MCP session ONLY.
    ///
    /// Cancels all active tool calls, emits a single clean interruption response
    /// for each in-flight call, permanently seals stdout (dropping the writer),
    /// disconnects this session's broker transport, and drops any late results.
    pub fn trigger_takeover(&self, reason: impl Into<String>) {
        let cancelled_ids = self
            .gate
            .terminate_and_seal(SessionTerminationReason::HumanTakeover {
                reason: reason.into(),
            });
        for req_id in cancelled_ids {
            self.transport.cancel_request(&req_id);
        }
        self.transport.disconnect();
    }

    /// Revoke this MCP session immediately with a canonical error code and reason.
    pub fn revoke(&self, code: impl Into<String>, reason: impl Into<String>) {
        let cancelled_ids =
            self.gate
                .terminate_and_seal(SessionTerminationReason::SessionRevoked {
                    code: code.into(),
                    reason: reason.into(),
                });
        for req_id in cancelled_ids {
            self.transport.cancel_request(&req_id);
        }
        self.transport.disconnect();
    }
}

/// Thread-safe in-memory [`Write`] buffer useful for deterministic in-process tests.
#[derive(Clone, Default)]
pub struct SharedOutputBuffer {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl SharedOutputBuffer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a snapshot of all bytes written so far.
    #[must_use]
    pub fn snapshot(&self) -> Vec<u8> {
        self.bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Return the snapshot decoded as UTF-8.
    #[must_use]
    pub fn snapshot_utf8(&self) -> String {
        String::from_utf8_lossy(&self.snapshot()).into_owned()
    }
}

impl Write for SharedOutputBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
