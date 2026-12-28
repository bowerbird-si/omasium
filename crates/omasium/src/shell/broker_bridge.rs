//! Live `omasium-broker` Unix-socket IPC listener (`BWB-1476`–`1486`, `BWB-1522`).
//!
//! Binds a local owner-only `0600` Unix domain socket (`OMASIUM_SOCKET` env override
//! or `omasium_broker::default_socket_path()`), enforces Linux `SO_PEERCRED` same-UID
//! checks and constant-time `PairingToken` authentication using the exact wire
//! protocol of `omasium-broker` (`WireClientMessage` / `WireServerMessage`), and
//! forwards requests to the foreground GPUI `Shell` window via a non-blocking
//! `async_channel` so `omasium-ctl`, `BrokerClient`, and the embedded `Agent` tab
//! can drive the live browser safely.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use omasium_broker::{
    BrokerError, CallerIdentity, ClientHandshake, MAX_FRAME_BYTES, PairingToken, WireClientMessage,
    WireServerMessage, default_socket_path,
};
use omasium_config::{OmasiumConfig, PanelTab};
use omasium_core::{
    BatchId, FolderId, FolderKind, OrgBatchStep, OrgOp, OrgScope, TabId, WindowId, WorkspaceId,
};
use omasium_engine::{EngineCapabilities, ViewId};
use omasium_library::ReadingListFilter;
use omasium_omarchy::{HyprlandClient, MprisController};
use omasium_protocol::{
    ActionCatalog, ActionRequest, ActionResponse, ActionStatus, CapabilitiesReport,
    PROTOCOL_VERSION, SessionCapabilities,
};
use omasium_routing::ExternalLinkRequest;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::archive::ArchiveScope;
use super::cef_engine::{EngineEffect, Page, ShellController};
use super::host_protocol::{HostCommand, ShieldMode as WireShieldMode};
use super::omarchy_bridge::{build_routing_engine, evaluate_external_url_live};
use super::origin::host_from_url;
use super::panel::RightPanelState;

/// Environment override for the local broker Unix socket path.
pub const SOCKET_ENV: &str = "OMASIUM_SOCKET";

/// Environment flag disabling the local broker Unix socket listener (useful in
/// isolated smoke harnesses when socket binding is undesired).
pub const DISABLE_BROKER_ENV: &str = "OMASIUM_DISABLE_BROKER";

/// Return `true` when `req` is an origin-only `page.wait` predicate (`origin` and/or
/// `origin_not`, with no DOM/URL-substring selectors) that can be evaluated purely from
/// browser-side tab origin metadata without ever taking a DOM snapshot.
#[must_use]
pub fn is_origin_only_wait_request(req: &ActionRequest) -> bool {
    if req.action.as_str() != "page.wait" {
        return false;
    }
    let has_origin_pred = req.args.get("origin").is_some() || req.args.get("origin_not").is_some();
    if !has_origin_pred {
        return false;
    }
    let has_dom_or_url = [
        "url",
        "selector",
        "locator",
        "ref",
        "role",
        "name",
        "text",
        "label",
        "placeholder",
    ]
    .iter()
    .any(|k| req.args.get(*k).is_some());
    !has_dom_or_url
}

/// Validate and normalize an `origin` / `origin_not` predicate to `scheme://host[:port]`.
pub fn normalize_origin_predicate(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return Err("Provide an HTTP or HTTPS origin (e.g. https://example.com)".into());
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|_| "Provide an HTTP or HTTPS origin (e.g. https://example.com)".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(
            "Origin predicate must be an http:// or https:// origin without credentials".into(),
        );
    }
    Ok(omasium_automation::redact_url_origin(trimmed))
}

fn evaluate_origin_request(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &ShellController,
    private_step_suspended: bool,
    is_wait: bool,
) -> ActionResponse {
    let tab_id = match resolve_target_tab_id(controller, req, true) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let Some(tab) = controller.tab(tab_id) else {
        return ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "tab_not_found",
            "Target tab is no longer available",
        );
    };
    if !caller.is_owner()
        && (tab.is_private
            || controller.is_private_workspace_active()
            || tab.profile_id != controller.active_profile_id())
    {
        return ActionResponse::err(
            req,
            ActionStatus::Denied,
            if tab.is_private || controller.is_private_workspace_active() {
                "private_window_forbidden"
            } else {
                "wrong_profile"
            },
            "The selected tab is outside this profile",
        );
    }

    let expected_origin = match req.args.get("origin") {
        Some(v) => match v.as_str().map(normalize_origin_predicate) {
            Some(Ok(norm)) => Some(norm),
            Some(Err(msg)) => {
                return ActionResponse::err(req, ActionStatus::Unsupported, "invalid_origin", msg);
            }
            None => {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_origin",
                    "Parameter 'origin' must be a string",
                );
            }
        },
        None => None,
    };
    let excluded_origin = match req.args.get("origin_not") {
        Some(v) => match v.as_str().map(normalize_origin_predicate) {
            Some(Ok(norm)) => Some(norm),
            Some(Err(msg)) => {
                return ActionResponse::err(req, ActionStatus::Unsupported, "invalid_origin", msg);
            }
            None => {
                return ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_origin",
                    "Parameter 'origin_not' must be a string",
                );
            }
        },
        None => None,
    };

    if private_step_suspended {
        let mut payload = json!({
            "tab_id": tab_id.to_string(),
            "origin": Value::Null,
            "redacted": true,
            "private_step_active": true,
            "handoff_state": "private_step",
        });
        if is_wait {
            payload["matched"] = json!(false);
        }
        return ActionResponse::ok(req, payload);
    }

    let current_origin = omasium_automation::redact_url_origin(&tab.current_url);
    if !is_wait {
        return ActionResponse::ok(
            req,
            json!({
                "tab_id": tab_id.to_string(),
                "origin": current_origin,
                "redacted": false,
                "private_step_active": false,
                "handoff_state": "ready",
            }),
        );
    }

    let is_web_origin =
        current_origin.starts_with("http://") || current_origin.starts_with("https://");
    let matches_expected = expected_origin
        .as_deref()
        .is_none_or(|exp| current_origin.eq_ignore_ascii_case(exp));
    let matches_excluded = excluded_origin
        .as_deref()
        .is_none_or(|exc| is_web_origin && !current_origin.eq_ignore_ascii_case(exc));
    let matched = matches_expected && matches_excluded;

    ActionResponse::ok(
        req,
        json!({
            "matched": matched,
            "tab_id": tab_id.to_string(),
            "origin": current_origin,
            "redacted": false,
            "private_step_active": false,
            "handoff_state": "ready",
        }),
    )
}

fn format_origin_wait_timeout_message(req: &ActionRequest, last_result: &Value) -> String {
    if last_result["private_step_active"] == true {
        return "timed out waiting for origin condition while a Private Step is active".into();
    }
    let current = last_result["origin"]
        .as_str()
        .unwrap_or(omasium_automation::REDACTED_PLACEHOLDER);
    let mut clauses = Vec::new();
    if let Some(exp) = req
        .args
        .get("origin")
        .and_then(Value::as_str)
        .and_then(|s| normalize_origin_predicate(s).ok())
    {
        clauses.push(format!("origin '{exp}'"));
    }
    if let Some(exc) = req
        .args
        .get("origin_not")
        .and_then(Value::as_str)
        .and_then(|s| normalize_origin_predicate(s).ok())
    {
        clauses.push(format!("origin leaving '{exc}'"));
    }
    let target_desc = if clauses.is_empty() {
        "origin condition".to_owned()
    } else {
        clauses.join(" and ")
    };
    format!("timed out waiting for {target_desc} (current origin: '{current}')")
}

const DEFAULT_DISPATCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolve the broker Unix socket path, honoring `OMASIUM_SOCKET` if set and non-empty.
#[must_use]
pub fn resolve_broker_socket_path() -> PathBuf {
    if let Some(raw) = env::var_os(SOCKET_ENV)
        && !raw.is_empty()
    {
        return PathBuf::from(raw);
    }
    default_socket_path()
}

/// True when `OMASIUM_DISABLE_BROKER` explicitly disables broker socket binding.
#[must_use]
pub fn is_broker_disabled_by_env() -> bool {
    env::var(DISABLE_BROKER_ENV)
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Request delivered from a broker socket worker thread to the foreground GPUI `Shell`.
pub struct BrokerRequestEnvelope {
    pub peer: Option<crate::agent_access::Peer>,
    pub caller: CallerIdentity,
    pub request: ActionRequest,
    pub reply_tx: mpsc::SyncSender<ActionResponse>,
}

/// Side effects emitted when dispatching a broker action against `ShellController`
/// + `RightPanelState`, applied cleanly by the foreground GPUI `Shell`.
#[derive(Debug, Default)]
pub struct BrokerUiEffects {
    pub engine_effects: Vec<EngineEffect>,
    pub host_commands: Vec<HostCommand>,
    pub sync_mpris_views: Vec<ViewId>,
    pub panel_changed: bool,
    pub save_session: bool,
    pub toast: Option<String>,
    pub open_archive_scope: Option<ArchiveScope>,
}

/// Forward one or more CLI / `xdg-open` (`%U`) URLs to an already-running local
/// Omasium instance via its owner-authenticated broker socket.
///
/// Returns `true` when every URL was accepted by the live instance so the
/// launching process can exit immediately without competing for the socket.
#[must_use]
pub fn try_forward_urls_to_running_instance(
    socket_path: &Path,
    urls: &[String],
    action: &str,
    profile: Option<&str>,
) -> bool {
    if is_broker_disabled_by_env() || urls.is_empty() || !socket_path.exists() {
        return false;
    }
    let token_path = PathBuf::from(format!("{}.token", socket_path.display()));
    let Ok(raw_token) = fs::read_to_string(&token_path) else {
        return false;
    };
    let trimmed = raw_token.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(mut client) = omasium_broker::BrokerClient::connect_owner(
        socket_path,
        PairingToken::from_raw(trimmed.to_owned()),
    ) else {
        return false;
    };
    let mut forwarded = 0usize;
    for (idx, url) in urls.iter().enumerate() {
        let use_route = url.starts_with("http://") || url.starts_with("https://");
        let req = ActionRequest::new(
            format!("cli-forward-{idx}"),
            omasium_protocol::ActionId::new(action),
        )
        .with_args(json!({
            "url": url,
            "activate": idx + 1 == urls.len(),
            "route": use_route,
            "app_profile": profile,
        }));
        match client.send(&req) {
            Ok(resp) if resp.status == ActionStatus::Ok => forwarded += 1,
            _ => return false,
        }
    }
    forwarded == urls.len()
}

/// Live local owner-only `0600` Unix socket server speaking the exact
/// `omasium-broker` JSON Lines protocol.
pub struct BrokerBridgeServer {
    socket_path: PathBuf,
    bound_socket_id: Option<(u64, u64)>,
    _lock_file: File,
    owner_token: PairingToken,
    request_rx: Option<async_channel::Receiver<BrokerRequestEnvelope>>,
    shutdown: Arc<AtomicBool>,
    private_step_suspended: Arc<AtomicBool>,
    active_streams: Arc<Mutex<Vec<UnixStream>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl BrokerBridgeServer {
    /// Start the default broker listener using `OMASIUM_SOCKET` or
    /// `omasium_broker::default_socket_path()`.
    ///
    /// Returns `None` gracefully when `OMASIUM_DISABLE_BROKER=1` is set or if
    /// binding fails (never preventing the browser window from launching).
    #[must_use]
    pub fn try_start_from_env() -> Option<Self> {
        if is_broker_disabled_by_env() {
            return None;
        }
        let path = resolve_broker_socket_path();
        match Self::bind(&path) {
            Ok(server) => Some(server),
            Err(err) => {
                eprintln!(
                    "omasium: broker socket unavailable at {} ({err}); continuing without IPC",
                    path.display()
                );
                None
            }
        }
    }

    /// Bind a private per-user `0600` Unix domain socket at `socket_path` with a
    /// freshly minted cryptographically random owner [`PairingToken`].
    pub fn bind(socket_path: impl AsRef<Path>) -> Result<Self, BrokerError> {
        let socket_path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        // Acquire a non-blocking exclusive singleton lock BEFORE touching any
        // existing socket pathname so a concurrent launch can never unlink or
        // hijack a live Omasium broker (`Astra P1`).
        let lock_path = PathBuf::from(format!("{}.lock", socket_path.display()));
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));
        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(BrokerError::Io(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "another live Omasium instance already owns {}",
                        socket_path.display()
                    ),
                )));
            }
            Err(TryLockError::Error(err)) => return Err(BrokerError::Io(err)),
        }
        if let Ok(meta) = fs::symlink_metadata(&socket_path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(&socket_path);
        }

        let owner_token = PairingToken::generate()?;
        let listener = UnixListener::bind(&socket_path)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        let bound_socket_id = fs::symlink_metadata(&socket_path)
            .ok()
            .map(|meta| (meta.dev(), meta.ino()));
        let token_path = PathBuf::from(format!("{}.token", socket_path.display()));
        if fs::write(&token_path, format!("{}\n", owner_token.as_str())).is_ok() {
            let _ = fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600));
        }

        let (request_tx, request_rx) = async_channel::bounded::<BrokerRequestEnvelope>(64);
        let shutdown = Arc::new(AtomicBool::new(false));
        let private_step_suspended = Arc::new(AtomicBool::new(false));
        let active_streams: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));

        let accept_shutdown = Arc::clone(&shutdown);
        let accept_streams = Arc::clone(&active_streams);
        let accept_token = owner_token.clone();

        let accept_thread = thread::Builder::new()
            .name("omasium-shell-broker".into())
            .spawn(move || {
                let mut workers: Vec<JoinHandle<()>> = Vec::new();
                for incoming in listener.incoming() {
                    if accept_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        if accept_shutdown.load(Ordering::SeqCst) {
                            break;
                        }
                        continue;
                    };
                    if accept_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let mut stream_id = None;
                    if let Ok(cloned) = stream.try_clone()
                        && let Ok(mut list) = accept_streams.lock()
                    {
                        let fd = cloned.as_raw_fd();
                        list.push(cloned);
                        stream_id = Some(fd);
                    }
                    let conn_token = accept_token.clone();
                    let conn_tx = request_tx.clone();
                    let conn_shutdown = Arc::clone(&accept_shutdown);
                    let conn_streams = Arc::clone(&accept_streams);
                    if let Ok(handle) = thread::Builder::new()
                        .name("omasium-shell-broker-conn".into())
                        .spawn(move || {
                            handle_connection(stream, conn_token, conn_tx, conn_shutdown);
                            if let Some(fd) = stream_id
                                && let Ok(mut list) = conn_streams.lock()
                            {
                                list.retain(|s| s.as_raw_fd() != fd);
                            }
                        })
                    {
                        workers.push(handle);
                    }
                    workers.retain(|h| !h.is_finished());
                }
                for handle in workers {
                    let _ = handle.join();
                }
            })?;

        Ok(Self {
            socket_path,
            bound_socket_id,
            _lock_file: lock_file,
            owner_token,
            request_rx: Some(request_rx),
            shutdown,
            private_step_suspended,
            active_streams,
            accept_thread: Some(accept_thread),
        })
    }

    /// Activate or lift Private Step suspension (e.g. while the GPUI Passkey Modal
    /// is open, `docs/auth-extensions.md` §4.3).
    #[cfg(test)]
    pub fn set_private_step_suspended(&self, suspended: bool) {
        self.private_step_suspended
            .store(suspended, Ordering::SeqCst);
    }

    /// Clone the shared Private Step suspension flag so multi-window shells can
    /// update suspension without owning the broker server directly.
    #[must_use]
    pub fn private_step_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.private_step_suspended)
    }

    /// True when Private Step suspension is currently active on this broker server.
    #[cfg(test)]
    #[must_use]
    pub fn is_private_step_suspended(&self) -> bool {
        self.private_step_suspended.load(Ordering::SeqCst)
    }

    /// Return the bound Unix domain socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Return the minted owner [`PairingToken`] injected into the embedded `Agent`
    /// tab (strictly stripped on Private tabs).
    #[must_use]
    pub fn owner_token(&self) -> &PairingToken {
        &self.owner_token
    }

    /// Take the non-blocking request receiver to drive on the foreground GPUI task.
    pub fn take_request_rx(&mut self) -> Option<async_channel::Receiver<BrokerRequestEnvelope>> {
        self.request_rx.take()
    }

    /// Gracefully stop accepting connections, close active client sockets, join
    /// worker threads, and remove the Unix socket file cleanly.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        self.request_rx.take();
        if let Ok(mut list) = self.active_streams.lock() {
            for s in list.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        let still_owns_socket = self.bound_socket_id.is_some_and(|expected| {
            fs::symlink_metadata(&self.socket_path)
                .ok()
                .is_some_and(|meta| (meta.dev(), meta.ino()) == expected)
        });
        if still_owns_socket {
            // Wake blocking `UnixListener::incoming()` cleanly without sleeps or polling.
            let _ = UnixStream::connect(&self.socket_path);
            if let Some(handle) = self.accept_thread.take() {
                let _ = handle.join();
            }
            let _ = fs::remove_file(&self.socket_path);
            let token_path = PathBuf::from(format!("{}.token", self.socket_path.display()));
            let _ = fs::remove_file(token_path);
        } else {
            self.accept_thread.take();
        }
    }
}

impl Drop for BrokerBridgeServer {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn handle_connection(
    stream: UnixStream,
    owner_token: PairingToken,
    request_tx: async_channel::Sender<BrokerRequestEnvelope>,
    shutdown: Arc<AtomicBool>,
) {
    let Ok(pid) = verify_peer_same_uid(&stream) else {
        return;
    };
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    // 1. Authenticate handshake must be the very first wire frame.
    let first_msg: WireClientMessage = match read_json_line(&mut reader) {
        Ok(Some(msg)) => msg,
        _ => return,
    };

    let caller = match first_msg {
        WireClientMessage::Authenticate {
            protocol_version,
            handshake,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let _ = write_json_line(
                    &mut writer,
                    &WireServerMessage::AuthRejected {
                        protocol_version: PROTOCOL_VERSION,
                        status: ActionStatus::Unsupported,
                        exit_code: ActionStatus::Unsupported.exit_code(),
                        reason: format!(
                            "unsupported protocol version {protocol_version} (expected {PROTOCOL_VERSION})"
                        ),
                    },
                );
                return;
            }
            match authenticate_handshake(&owner_token, &handshake) {
                Ok(identity) => {
                    if write_json_line(
                        &mut writer,
                        &WireServerMessage::Authenticated {
                            protocol_version: PROTOCOL_VERSION,
                            caller: identity.summary(),
                        },
                    )
                    .is_err()
                    {
                        return;
                    }
                    identity
                }
                Err(reason) => {
                    let _ = write_json_line(
                        &mut writer,
                        &WireServerMessage::AuthRejected {
                            protocol_version: PROTOCOL_VERSION,
                            status: ActionStatus::Denied,
                            exit_code: ActionStatus::Denied.exit_code(),
                            reason,
                        },
                    );
                    return;
                }
            }
        }
        _ => {
            let _ = write_json_line(
                &mut writer,
                &WireServerMessage::AuthRejected {
                    protocol_version: PROTOCOL_VERSION,
                    status: ActionStatus::Denied,
                    exit_code: ActionStatus::Denied.exit_code(),
                    reason: "first wire message must be Authenticate".into(),
                },
            );
            return;
        }
    };

    let peer = if matches!(caller, CallerIdentity::ExternalClient { .. }) {
        crate::agent_access::Peer::from_pid(pid)
    } else {
        None
    };
    // 2. Dispatch framed ActionRequests to the foreground GPUI shell cleanly.
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let msg: WireClientMessage = match read_json_line(&mut reader) {
            Ok(Some(m)) => m,
            Ok(None) | Err(_) => break,
        };
        match msg {
            WireClientMessage::Request(req) => {
                let timeout = req
                    .timeout_ms
                    .map(Duration::from_millis)
                    .unwrap_or(DEFAULT_DISPATCH_TIMEOUT);
                // The worker can wait for a human or an origin transition without
                // occupying the UI thread. Only read-only status/origin checks repeat.
                let started = std::time::Instant::now();
                let origin_wait = is_origin_only_wait_request(&req) && !req.dry_run;
                let wait = if req.action.as_str() == "supervision.status"
                    && !req.dry_run
                    && matches!(caller, CallerIdentity::ExternalClient { .. })
                {
                    req.args
                        .get("wait_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or_default()
                        .min(60_000)
                } else if origin_wait {
                    req.args
                        .get("timeout_ms")
                        .and_then(Value::as_u64)
                        .or(req.timeout_ms)
                        .unwrap_or(5_000)
                        .clamp(100, 60_000)
                } else {
                    0
                };
                let timeout = if (req.timeout_ms.is_none() && wait > 0)
                    || (origin_wait && timeout < Duration::from_millis(wait + 500))
                {
                    Duration::from_millis(wait + 1500)
                } else {
                    timeout
                };
                let limit = Duration::from_millis(wait)
                    .min(timeout.saturating_sub(Duration::from_millis(250)));
                let mut scope = None;
                let resp = loop {
                    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                    let envelope = BrokerRequestEnvelope {
                        peer: peer.clone(),
                        caller: caller.clone(),
                        request: *req.clone(),
                        reply_tx,
                    };
                    let resp = if request_tx.send_blocking(envelope).is_err() {
                        ActionResponse::err(
                            &req,
                            ActionStatus::Disconnected,
                            "shell_disconnected",
                            "Omasium browser window is shutting down",
                        )
                    } else {
                        match reply_rx.recv_timeout(timeout.saturating_sub(started.elapsed())) {
                            Ok(r) => r,
                            Err(mpsc::RecvTimeoutError::Timeout) => ActionResponse::err(
                                &req,
                                ActionStatus::Timeout,
                                "dispatch_timeout",
                                "browser UI did not reply before request timeout",
                            ),
                            Err(mpsc::RecvTimeoutError::Disconnected) => ActionResponse::err(
                                &req,
                                ActionStatus::Disconnected,
                                "shell_disconnected",
                                "browser UI closed before completing request",
                            ),
                        }
                    };
                    if wait == 0 || shutdown.load(Ordering::SeqCst) {
                        break resp;
                    }
                    if origin_wait {
                        if resp.status != ActionStatus::Ok {
                            break resp;
                        }
                        if let Some(result) = &resp.result {
                            if result["matched"] == true {
                                break resp;
                            }
                            if started.elapsed() >= limit {
                                break ActionResponse::err(
                                    &req,
                                    ActionStatus::Timeout,
                                    "wait_timeout",
                                    format_origin_wait_timeout_message(&req, result),
                                );
                            }
                        } else {
                            break resp;
                        }
                        thread::sleep(
                            Duration::from_millis(150).min(limit.saturating_sub(started.elapsed())),
                        );
                        continue;
                    }
                    let waiting = resp.result.as_ref().is_some_and(|r| {
                        r["pending_decision"] == true
                            || r["paused"] == true
                            || r["private_step_active"] == true
                    }) || resp
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == "private_step_suspended");
                    if let Some(result) = &resp.result {
                        let current = (result["profile_id"].clone(), result["window_id"].clone());
                        if scope.as_ref().is_some_and(|old| old != &current) {
                            break ActionResponse::err(
                                &req,
                                ActionStatus::StaleTarget,
                                "handoff_target_changed",
                                "Window or profile changed. Select the intended target again.",
                            );
                        }
                        scope = Some(current);
                    }
                    if !waiting || started.elapsed() >= limit {
                        break resp;
                    }
                    thread::sleep(
                        Duration::from_millis(180).min(limit.saturating_sub(started.elapsed())),
                    );
                };
                if write_json_line(&mut writer, &WireServerMessage::Response(Box::new(resp)))
                    .is_err()
                {
                    break;
                }
            }
            WireClientMessage::Cancel { .. } => {}
            WireClientMessage::Authenticate { .. } => {
                let _ = write_json_line(
                    &mut writer,
                    &WireServerMessage::AuthRejected {
                        protocol_version: PROTOCOL_VERSION,
                        status: ActionStatus::Denied,
                        exit_code: ActionStatus::Denied.exit_code(),
                        reason:
                            "connection is already authenticated; re-authentication is forbidden"
                                .into(),
                    },
                );
                break;
            }
        }
    }
}

fn authenticate_handshake(
    owner_token: &PairingToken,
    handshake: &ClientHandshake,
) -> Result<CallerIdentity, String> {
    match handshake {
        ClientHandshake::Owner { token } => {
            if token.as_str().is_empty() || !owner_token.matches(token.as_str()) {
                return Err("invalid or revoked owner pairing token".into());
            }
            Ok(CallerIdentity::Owner {
                pairing_id: "pair_local_owner".into(),
                label: "omasium-owner".into(),
            })
        }
        ClientHandshake::External { client_id } => {
            let clean = client_id.trim();
            if clean.is_empty()
                || clean.len() > 96
                || !clean
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_. :/".contains(&c))
            {
                return Err("Use a short, printable client identifier".into());
            }
            static NEXT_CONNECTION: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(1);
            Ok(CallerIdentity::ExternalClient {
                session_id: format!("ext_{}", NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed)),
                client_id: clean.to_owned(),
            })
        }
        ClientHandshake::OrganizeGrant { .. } => {
            Err("invalid or unrecognized organize grant token".into())
        }
        ClientHandshake::Loan { .. } => Err("invalid or unrecognized loan token".into()),
    }
}

// ============================================================================
// Foreground Action Dispatch Against Live Shell State
// ============================================================================

/// Execute a single authenticated [`ActionRequest`] against live `ShellController`,
/// `RightPanelState`, `MprisController`, and configuration, returning both the
/// wire [`ActionResponse`] and [`BrokerUiEffects`] for GPUI / `omasium-cef`.
#[cfg(test)]
pub fn dispatch_broker_action(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &mut ShellController,
    panel: &mut RightPanelState,
    mpris: Option<&MprisController>,
    config: &OmasiumConfig,
    config_dir: &Path,
) -> (ActionResponse, BrokerUiEffects) {
    dispatch_broker_action_with_private_step(
        caller, req, controller, panel, mpris, config, config_dir, false, false,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn dispatch_broker_action_with_private_step(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &mut ShellController,
    panel: &mut RightPanelState,
    mpris: Option<&MprisController>,
    config: &OmasiumConfig,
    config_dir: &Path,
    private_step_suspended: bool,
    approved_browser_access: bool,
) -> (ActionResponse, BrokerUiEffects) {
    let access = crate::agent_access::ExternalAccessOutcome {
        browse: approved_browser_access,
        organize: false,
        client_key: None,
    };
    let mut batches = BTreeMap::new();
    dispatch_broker_action_with_access(
        caller,
        req,
        controller,
        panel,
        mpris,
        config,
        config_dir,
        private_step_suspended,
        &access,
        &mut batches,
    )
}

/// Execute an authenticated [`ActionRequest`] with explicit Private Step suspension
/// enforcement (`docs/auth-extensions.md` §4.3) and separated Browse vs Organize
/// external grants (`docs/organization.md` §6).
#[allow(clippy::too_many_arguments)]
pub fn dispatch_broker_action_with_access(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &mut ShellController,
    panel: &mut RightPanelState,
    mpris: Option<&MprisController>,
    config: &OmasiumConfig,
    config_dir: &Path,
    private_step_suspended: bool,
    external_access: &crate::agent_access::ExternalAccessOutcome,
    client_org_batches: &mut BTreeMap<BatchId, String>,
) -> (ActionResponse, BrokerUiEffects) {
    let approved_browser_access = external_access.browse;
    let approved_organize_access = external_access.organize;
    let mut effects = BrokerUiEffects::default();

    if req.protocol_version != PROTOCOL_VERSION {
        return (
            ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "protocol_version_mismatch",
                format!(
                    "unsupported protocol version {} (expected {})",
                    req.protocol_version, PROTOCOL_VERSION
                ),
            ),
            effects,
        );
    }

    let action = req.action.as_str();

    // 0. Unconditionally refuse any external/IPC attempt to drive the human-only Passkey Modal.
    if is_forbidden_passkey_ipc_action(action) {
        return (
            ActionResponse::err(
                req,
                ActionStatus::Denied,
                "human_only_passkey",
                format!(
                    "action '{action}' is strictly human-owner UI only and cannot be driven over IPC"
                ),
            ),
            effects,
        );
    }

    // 1. `capabilities` is always inspectable so clients can observe Private Step suspension.
    if action == "capabilities" {
        let session = if caller.is_owner() && !private_step_suspended {
            SessionCapabilities {
                caller_kind: "owner".into(),
                can_access_private_windows: true,
                can_mutate_organization: true,
                can_mutate_tabs: true,
                can_access_owner_only: true,
                private_step_suspended: false,
                granted_actions: Vec::new(),
            }
        } else {
            SessionCapabilities {
                caller_kind: caller.summary().kind,
                can_access_private_windows: false,
                can_mutate_organization: approved_organize_access && !private_step_suspended,
                can_mutate_tabs: approved_browser_access && !private_step_suspended,
                can_access_owner_only: false,
                private_step_suspended,
                granted_actions: if !private_step_suspended {
                    crate::agent_access::granted_actions_for(
                        approved_browser_access,
                        approved_organize_access,
                    )
                } else {
                    vec![]
                },
            }
        };
        let report = CapabilitiesReport {
            protocol_version: PROTOCOL_VERSION,
            engine: EngineCapabilities {
                supports_web_lifecycle_freeze: true,
                supports_cooperative_close: true,
                supports_accessibility_tree: true,
                supports_accelerated_surfaces: true,
                supports_isolated_workers: false,
            },
            session,
        };
        return (
            ActionResponse::ok(
                req,
                serde_json::to_value(report).unwrap_or_else(|_| json!({})),
            ),
            effects,
        );
    }

    // 2. Active Private Step (Passkey Modal or Private Hand-off) halts ALL external
    //    CLI / MCP / Agent actions immediately, except safe redacted origin status reads
    //    for already-authorized callers (`origin: null, private_step_active: true`).
    if private_step_suspended {
        let is_origin_read = action == "page.origin";
        let is_origin_wait = is_origin_only_wait_request(req);
        if (is_origin_read || is_origin_wait) && (caller.is_owner() || approved_browser_access) {
            return (
                evaluate_origin_request(caller, req, controller, true, is_origin_wait),
                effects,
            );
        }
        return (
            ActionResponse::err(
                req,
                ActionStatus::Denied,
                "private_step_suspended",
                "external CLI/MCP/Agent access is suspended during an active Private Step (Passkey Modal open)",
            ),
            effects,
        );
    }

    // 3. Public discovery actions are callable by any authenticated caller outside Private Step.
    match action {
        "commands" => {
            let catalog = ActionCatalog::standard();
            let domain_filter = req.args.get("domain").and_then(Value::as_str);
            let actions: Vec<_> = catalog
                .list()
                .into_iter()
                .filter(|spec| match domain_filter {
                    Some(d) => serde_json::to_value(spec.domain)
                        .ok()
                        .and_then(|v| v.as_str().map(|s| s.eq_ignore_ascii_case(d)))
                        .unwrap_or(false),
                    None => true,
                })
                .collect();
            return (
                ActionResponse::ok(
                    req,
                    json!({
                        "protocol_version": PROTOCOL_VERSION,
                        "count": actions.len(),
                        "actions": actions,
                    }),
                ),
                effects,
            );
        }
        "describe" => {
            let Some(name) = req.args.get("action").and_then(Value::as_str) else {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "describe requires string parameter 'action'",
                    ),
                    effects,
                );
            };
            return match ActionCatalog::standard().describe(name) {
                Some(spec) => (ActionResponse::ok(req, json!({ "spec": spec })), effects),
                None => (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "unknown_action",
                        format!("unknown action '{name}'"),
                    ),
                    effects,
                ),
            };
        }
        _ => {}
    }

    // 2. Enforce strict authority boundary: non-owner external clients cannot mutate
    //    or inspect owner tabs, notes, extensions, vault, shield, or Private windows.
    //    Browsing grants and Organize grants are strictly separate and never escalate.
    let external_allowed = if caller.is_owner() {
        true
    } else if matches!(action, "tab.list" | "tabs.list") {
        approved_browser_access || approved_organize_access
    } else if crate::agent_access::is_organize_only(action) {
        approved_organize_access
    } else {
        approved_browser_access && crate::agent_access::eligible(action)
    };
    if !external_allowed {
        return (
            ActionResponse::err(
                req,
                ActionStatus::Denied,
                "owner_authority_required",
                format!(
                    "action '{}' requires owner authority or an approved grant (caller: {})",
                    action,
                    caller.summary().kind
                ),
            ),
            effects,
        );
    }

    // Refuse `--dry-run` cleanly without mutating state for actions that do not support it.
    if req.dry_run && action != "organization.apply" {
        return (
            ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "dry_run_unsupported",
                format!("--dry-run is only supported for organization.apply (not '{action}')"),
            ),
            effects,
        );
    }

    // 3. Execute live owner actions against `ShellController` & `RightPanelState`.
    let resp = match action {
        "window.list" => {
            ActionResponse::ok(req, json!({"windows":[window_summary(controller,panel)]}))
        }
        "rail.toggle" => {
            let folded = match req.args.get("folded").and_then(Value::as_bool) {
                Some(explicit) => {
                    controller.set_rail_folded(explicit);
                    explicit
                }
                None => controller.toggle_rail_folded(),
            };
            effects.save_session = true;
            ActionResponse::ok(req, json!({ "rail_folded": folded }))
        }
        "tab.list" | "tabs.list" => {
            let active_id = controller.active_tab_id();
            let filter_window = req
                .target
                .window_id
                .as_deref()
                .or_else(|| req.args.get("window_id").and_then(Value::as_str));
            let filter_workspace = req
                .target
                .workspace_id
                .as_deref()
                .or_else(|| req.args.get("workspace_id").and_then(Value::as_str))
                .or_else(|| req.args.get("workspace").and_then(Value::as_str));
            if !caller.is_owner()
                && filter_workspace.is_some_and(|w| w.eq_ignore_ascii_case("private"))
            {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "private_window_forbidden",
                        "Private windows are strictly excluded from tab.list",
                    ),
                    effects,
                );
            }
            let mut tabs = if caller.is_owner() || approved_organize_access {
                let filter_win_id = match filter_window {
                    Some(raw) => match WindowId::from_str(raw) {
                        Ok(wid) => {
                            if !caller.is_owner()
                                && controller
                                    .state()
                                    .window(wid)
                                    .is_some_and(|w| w.is_private())
                            {
                                return (
                                    ActionResponse::err(
                                        req,
                                        ActionStatus::Denied,
                                        "private_window_forbidden",
                                        "Private windows are strictly excluded from tab.list",
                                    ),
                                    effects,
                                );
                            }
                            Some(wid)
                        }
                        Err(_) => {
                            return (
                                ActionResponse::err(
                                    req,
                                    ActionStatus::StaleTarget,
                                    "invalid_window_id",
                                    format!("malformed window_id '{raw}'"),
                                ),
                                effects,
                            );
                        }
                    },
                    None => None,
                };
                let mut rows = Vec::new();
                for win in controller.state().windows() {
                    if !caller.is_owner() && !window_visible_to_organize(caller, controller, win) {
                        continue;
                    }
                    if filter_win_id.is_some_and(|fw| win.id != fw) {
                        continue;
                    }
                    if let Some(fws) = filter_workspace {
                        let matches = if let Ok(ws_id) = WorkspaceId::from_str(fws) {
                            win.workspace_id == Some(ws_id)
                        } else {
                            window_workspace_name(controller, win).eq_ignore_ascii_case(fws)
                                || (win.workspace_id.is_none()
                                    && (fws.eq_ignore_ascii_case("main")
                                        || fws.eq_ignore_ascii_case("default")))
                        };
                        if !matches {
                            continue;
                        }
                    }
                    rows.extend(workspace_tabs(controller, win.id));
                }
                rows
            } else {
                // Browse-only external clients stay strictly scoped to the active window.
                if let Some(raw) = filter_window
                    && raw != controller.window_id().to_string()
                {
                    return (
                        ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "wrong_window",
                            "Browse-only grants are scoped to the active workspace window",
                        ),
                        effects,
                    );
                }
                tab_summaries(controller)
            };
            if !caller.is_owner() {
                tabs.retain(|row| {
                    row["tab_id"]
                        .as_str()
                        .and_then(|id| id.parse::<TabId>().ok())
                        .and_then(|id| controller.tab(id))
                        .is_some_and(|t| {
                            !t.is_private && t.profile_id == controller.active_profile_id()
                        })
                });
                for row in &mut tabs {
                    if let Some(raw_url) = row["url"].as_str().map(str::to_owned) {
                        let safe_route = omasium_automation::redact_url_origin_path(&raw_url);
                        let safe_origin = omasium_automation::redact_url_origin(&raw_url);
                        row["url"] = json!(safe_route);
                        row["origin"] = json!(safe_origin);
                    }
                    if let Some(raw_title) = row["title"].as_str().map(str::to_owned)
                        && (raw_title.starts_with("http://") || raw_title.starts_with("https://"))
                    {
                        row["title"] =
                            json!(omasium_automation::redact_url_origin_path(&raw_title));
                    }
                }
            }
            ActionResponse::ok(
                req,
                json!({
                    "window_id": controller.window_id().to_string(),
                    "active_tab_id": active_id.map(|t| t.to_string()),
                    "tabs": tabs,
                }),
            )
        }
        "page.origin" => evaluate_origin_request(caller, req, controller, false, false),
        "page.wait" if is_origin_only_wait_request(req) => {
            evaluate_origin_request(caller, req, controller, false, true)
        }
        "tab.open" => {
            let url = req
                .args
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("omasium://start");
            let background = req
                .args
                .get("background")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let activate = req
                .args
                .get("activate")
                .and_then(Value::as_bool)
                .unwrap_or(!background);
            let use_routing = req
                .args
                .get("route")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            if use_routing && (url.starts_with("http://") || url.starts_with("https://")) {
                match evaluate_external_url_live(url, None, config, config_dir, controller.state())
                {
                    Ok(explanation) => {
                        match super::omarchy_bridge::apply_route_explanation(
                            controller,
                            &explanation,
                        ) {
                            Ok((outcome, fx)) => {
                                effects.engine_effects.extend(fx);
                                effects.save_session = true;
                                effects.toast = outcome.toast.clone();
                                ActionResponse::ok(
                                    req,
                                    json!({
                                        "tab_id": outcome.tab_id.map(|t| t.to_string()),
                                        "window_id": controller.window_id().to_string(),
                                        "url": outcome.cleaned_url,
                                        "reused": outcome.reused_existing,
                                    }),
                                )
                            }
                            Err(err) => ActionResponse::err(
                                req,
                                ActionStatus::Unsupported,
                                "tab_open_failed",
                                err.to_string(),
                            ),
                        }
                    }
                    Err(err) => ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "invalid_url",
                        err.to_string(),
                    ),
                }
            } else {
                let Some(page) = Page::resolve(url) else {
                    return (
                        ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "invalid_url",
                            format!("unnavigable URL '{url}'"),
                        ),
                        effects,
                    );
                };
                let opener = controller.active_tab_id();
                let profile = (!caller.is_owner()).then(|| controller.active_profile_id());
                match controller.open_new_tab_in_profile(page.clone(), opener, profile, activate) {
                    Ok((tab_id, fx)) => {
                        effects.engine_effects.extend(fx);
                        effects.save_session = true;
                        ActionResponse::ok(
                            req,
                            json!({
                                "tab_id": tab_id.to_string(),
                                "window_id": controller.window_id().to_string(),
                                "url": page.address(),
                                "activated": activate,
                            }),
                        )
                    }
                    Err(err) => ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "tab_open_failed",
                        err.to_string(),
                    ),
                }
            }
        }
        "tab.activate" | "tab.focus" => match resolve_target_tab_id(controller, req, false) {
            Ok(tab_id) => match controller.activate_tab(tab_id) {
                Ok(fx) => {
                    effects.engine_effects.extend(fx);
                    effects.save_session = true;
                    ActionResponse::ok(
                        req,
                        json!({
                            "tab_id": tab_id.to_string(),
                            "window_id": controller.window_id().to_string(),
                        }),
                    )
                }
                Err(err) => ActionResponse::err(
                    req,
                    ActionStatus::StaleTarget,
                    "tab_not_found",
                    err.to_string(),
                ),
            },
            Err(resp) => *resp,
        },
        "tab.close" => match resolve_target_tab_id(controller, req, true) {
            Ok(tab_id) => match controller.close_tab(tab_id) {
                Ok((next_tab, fx)) => {
                    if let Some(m) = mpris {
                        let _ = m.remove_tab(tab_id);
                    }
                    effects.engine_effects.extend(fx);
                    effects.save_session = true;
                    ActionResponse::ok(
                        req,
                        json!({
                            "closed_tab_id": tab_id.to_string(),
                            "next_focused_tab_id": next_tab.map(|t| t.to_string()),
                        }),
                    )
                }
                Err(err) => ActionResponse::err(
                    req,
                    ActionStatus::StaleTarget,
                    "tab_close_failed",
                    err.to_string(),
                ),
            },
            Err(resp) => *resp,
        },
        "tab.navigate" | "tab.reload" | "tab.back" | "tab.forward" => {
            let page = if action == "tab.navigate" {
                let Some(url) = req.args.get("url").and_then(Value::as_str) else {
                    return (
                        ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "tab.navigate requires string parameter 'url'",
                        ),
                        effects,
                    );
                };
                let Some(page) = Page::resolve(url) else {
                    return (
                        ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "invalid_url",
                            format!("unnavigable URL '{url}'"),
                        ),
                        effects,
                    );
                };
                Some(page)
            } else {
                None
            };
            // Operate directly on the target tab without stealing the owner's active tab focus.
            let tab = match resolve_target_tab_id(controller, req, true) {
                Ok(tab) => tab,
                Err(response) => return (*response, effects),
            };
            if controller.tab(tab).is_none() {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::StaleTarget,
                        "tab_not_found",
                        "Target tab is no longer available",
                    ),
                    effects,
                );
            }
            let mut result = json!({
                "tab_id": tab.to_string(),
                "ok": true,
                "background": controller.active_tab_id() != Some(tab),
            });
            let (operation, error) = match page {
                Some(page) => {
                    result["url"] = json!(page.address());
                    (controller.navigate_tab(tab, page), "navigate_failed")
                }
                None if action == "tab.reload" => (controller.reload_tab(tab), "reload_failed"),
                None if action == "tab.back" => (controller.go_back_tab(tab), "back_failed"),
                None => (controller.go_forward_tab(tab), "forward_failed"),
            };
            match operation {
                Ok(fx) => {
                    effects.engine_effects.extend(fx);
                    effects.save_session = true;
                    ActionResponse::ok(req, result)
                }
                Err(err) => {
                    ActionResponse::err(req, ActionStatus::Unsupported, error, err.to_string())
                }
            }
        }

        // --- Right Panel (`panel.open`, `panel.close`, `panel.toggle`, `panel.maximize`, `panel.restore`) ---
        "panel.open" => {
            let tab = req
                .args
                .get("tab")
                .and_then(Value::as_str)
                .map(parse_panel_tab)
                .transpose();
            match tab {
                Ok(Some(t)) => {
                    panel.open_tab(t);
                    effects.panel_changed = true;
                    ActionResponse::ok(
                        req,
                        json!({
                            "open": panel.open,
                            "tab": panel_tab_key(panel.active_tab),
                            "maximized": panel.maximized,
                        }),
                    )
                }
                Ok(None) => {
                    panel.open = true;
                    effects.panel_changed = true;
                    ActionResponse::ok(
                        req,
                        json!({
                            "open": panel.open,
                            "tab": panel_tab_key(panel.active_tab),
                            "maximized": panel.maximized,
                        }),
                    )
                }
                Err(bad) => ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "invalid_panel_tab",
                    format!("unknown panel tab '{bad}' (expected about|note|read|saved|agent)"),
                ),
            }
        }
        "panel.close" => {
            panel.close();
            effects.panel_changed = true;
            ActionResponse::ok(req, json!({ "open": false }))
        }
        "panel.toggle" => {
            let open = panel.toggle();
            effects.panel_changed = true;
            ActionResponse::ok(
                req,
                json!({
                    "open": open,
                    "tab": panel_tab_key(panel.active_tab),
                }),
            )
        }
        "panel.maximize" => {
            panel.open = true;
            panel.maximized = true;
            effects.panel_changed = true;
            ActionResponse::ok(
                req,
                json!({
                    "open": true,
                    "maximized": true,
                    "tab": panel_tab_key(panel.active_tab),
                }),
            )
        }
        "panel.restore" => {
            panel.restore_from_maximize();
            effects.panel_changed = true;
            ActionResponse::ok(
                req,
                json!({
                    "open": panel.open,
                    "maximized": panel.maximized,
                    "tab": panel_tab_key(panel.active_tab),
                }),
            )
        }

        // --- Shield (`shield.status`, `shield.set` / `shield.set_mode`, `shield.allow`, `shield.zap`) ---
        "shield.status" => {
            let target_tid = resolve_target_tab_id(controller, req, true).ok();
            let tab = target_tid.and_then(|tid| controller.tab(tid));
            let view_id = tab.and_then(|t| t.view_id);
            let live = view_id.and_then(|vid| controller.view_shield_status(vid));
            let host = req
                .target
                .host
                .clone()
                .or_else(|| {
                    req.args
                        .get("host")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .or_else(|| live.map(|s| s.host.clone()).filter(|h| !h.is_empty()))
                .or_else(|| tab.map(|t| host_from_url(&t.current_url)))
                .unwrap_or_default();
            let persisted = (!host.is_empty())
                .then(|| controller.persisted_shield_override(&host))
                .flatten();
            let mode = live
                .map(|s| s.mode.as_str())
                .or_else(|| persisted.as_ref().map(|p| p.mode.as_str()))
                .unwrap_or("standard");
            let show_lowered = live
                .map(|s| s.show_lowered_indicator)
                .unwrap_or(mode == "off");
            ActionResponse::ok(
                req,
                json!({
                    "host": host,
                    "mode": mode,
                    "blocked_count": live.map_or(0, |s| s.blocked_count),
                    "show_lowered_indicator": show_lowered,
                    "has_override": persisted.is_some(),
                    "allowed_hosts": persisted.map(|p| p.allowed_hosts).unwrap_or_default(),
                    "recent_blocks": live.map(|s| s.recent_blocks.clone()).unwrap_or_default(),
                }),
            )
        }
        "shield.set" | "shield.set_mode" => {
            let host = req
                .target
                .host
                .clone()
                .or_else(|| {
                    req.args
                        .get("host")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .or_else(|| {
                    controller
                        .active_tab()
                        .map(|t| host_from_url(&t.current_url))
                })
                .unwrap_or_default();
            let Some(mode_raw) = req.args.get("mode").and_then(Value::as_str) else {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "shield.set_mode requires string parameter 'mode' (off|standard|strict)",
                    ),
                    effects,
                );
            };
            let Some(mode) = WireShieldMode::parse(mode_raw) else {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "invalid_mode",
                        format!("invalid shield mode '{mode_raw}' (expected off|standard|strict)"),
                    ),
                    effects,
                );
            };
            if host.is_empty() {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_host",
                        "shield.set_mode requires a target host or active web tab",
                    ),
                    effects,
                );
            }
            let cmd = controller.set_host_shield_mode(&host, mode);
            effects.host_commands.push(cmd);
            effects.toast = Some(format!("Shield for {host}: {}", mode.as_str()));
            ActionResponse::ok(
                req,
                json!({
                    "host": host.to_ascii_lowercase(),
                    "mode": mode.as_str(),
                    "show_lowered_indicator": mode == WireShieldMode::Off,
                }),
            )
        }
        "shield.allow" => {
            let Some(blocked_host) = req.args.get("host").and_then(Value::as_str) else {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "shield.allow requires string parameter 'host'",
                    ),
                    effects,
                );
            };
            let on_site = req
                .args
                .get("on")
                .or_else(|| req.args.get("on_site"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    controller
                        .active_tab()
                        .map(|t| host_from_url(&t.current_url))
                })
                .unwrap_or_default();
            if on_site.is_empty() {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "shield.allow requires 'on' first-party host",
                    ),
                    effects,
                );
            }
            let cmd = controller.allow_shield_host(blocked_host, &on_site);
            effects.host_commands.push(cmd);
            effects.toast = Some(format!("Allowed {blocked_host} on {on_site}"));
            ActionResponse::ok(
                req,
                json!({
                    "host": blocked_host.trim().to_ascii_lowercase(),
                    "on_site": on_site.trim().to_ascii_lowercase(),
                }),
            )
        }
        "shield.zap" => {
            let Some(selector) = req.args.get("selector").and_then(Value::as_str) else {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "shield.zap requires string parameter 'selector'",
                    ),
                    effects,
                );
            };
            if let Some(cmd) = controller.zap_selector_active(selector) {
                effects.host_commands.push(cmd);
                effects.toast = Some(format!("Zapped `{selector}`"));
                ActionResponse::ok(req, json!({ "selector": selector.trim() }))
            } else {
                ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "no_active_web_tab",
                    "shield.zap requires an active web tab with a valid host",
                )
            }
        }

        // --- Downloads (`downloads.list`, `downloads.pause`, `downloads.resume`, `downloads.cancel`) ---
        "downloads.list" => {
            let mut items = Vec::new();
            let mut seen_store_ids = std::collections::BTreeSet::new();
            for live in controller.live_downloads() {
                if let Some(sid) = live.store_id {
                    seen_store_ids.insert(sid);
                }
                items.push(json!({
                    "download_id": live.download_id,
                    "store_id": live.store_id.map(|id| id.to_string()),
                    "filename": live.filename,
                    "url": live.url,
                    "full_path": live.full_path,
                    "received_bytes": live.received_bytes,
                    "total_bytes": live.total_bytes,
                    "percent_complete": live.percent_complete,
                    "current_speed": live.current_speed,
                    "state": format!("{:?}", live.state).to_ascii_lowercase(),
                    "is_private": live.is_private,
                    "live": true,
                }));
            }
            for rec in controller.downloads() {
                if seen_store_ids.contains(&rec.id) {
                    continue;
                }
                items.push(json!({
                    "store_id": rec.id.to_string(),
                    "filename": rec.filename,
                    "url": rec.url,
                    "full_path": rec.target_path,
                    "received_bytes": rec.received_bytes,
                    "total_bytes": rec.total_bytes,
                    "state": format!("{:?}", rec.state).to_ascii_lowercase(),
                    "is_private": false,
                    "live": false,
                }));
            }
            ActionResponse::ok(req, json!({ "downloads": items }))
        }
        "downloads.pause" => match parse_download_id_arg(req) {
            Ok(download_id) => {
                let filename = controller
                    .live_download(download_id)
                    .map(|d| d.filename.clone());
                effects
                    .host_commands
                    .push(controller.pause_download(download_id));
                ActionResponse::ok(
                    req,
                    json!({ "download_id": download_id, "paused": true, "filename": filename }),
                )
            }
            Err(resp) => *resp,
        },
        "downloads.resume" => match parse_download_id_arg(req) {
            Ok(download_id) => {
                effects
                    .host_commands
                    .push(controller.resume_download(download_id));
                ActionResponse::ok(req, json!({ "download_id": download_id, "resumed": true }))
            }
            Err(resp) => *resp,
        },
        "downloads.cancel" => match parse_download_id_arg(req) {
            Ok(download_id) => {
                effects
                    .host_commands
                    .push(controller.cancel_download(download_id));
                ActionResponse::ok(
                    req,
                    json!({ "download_id": download_id, "cancelled": true }),
                )
            }
            Err(resp) => *resp,
        },
        "archive.downloads" => {
            effects.open_archive_scope = Some(ArchiveScope::Downloads);
            ActionResponse::ok(req, json!({ "scope": "downloads" }))
        }

        // --- Media (`media.list`, `media.mute` / `media.toggle_mute`) ---
        "media.list" => {
            let views: Vec<Value> = controller
                .audible_views()
                .into_iter()
                .map(|(vid, audio)| {
                    let tab = controller.state().tab_by_view(vid);
                    json!({
                        "view_id": vid.raw(),
                        "tab_id": tab.map(|t| t.id.to_string()),
                        "title": tab.map(|t| if t.is_private {
                            omasium_omarchy::PRIVATE_PLAYBACK_TITLE.to_owned()
                        } else {
                            t.title.clone()
                        }),
                        "audible": audio.audible,
                        "muted": audio.muted,
                        "is_private": tab.is_some_and(|t| t.is_private),
                    })
                })
                .collect();
            let mpris_snap = mpris.map(MprisController::snapshot);
            ActionResponse::ok(
                req,
                json!({
                    "audible_tabs": views,
                    "mpris": mpris_snap,
                }),
            )
        }
        "media.mute" | "media.toggle_mute" => {
            let target_tid = match resolve_target_tab_id(controller, req, true) {
                Ok(tid) => tid,
                Err(resp) => return (*resp, effects),
            };
            let Some(view_id) = controller.tab(target_tid).and_then(|t| t.view_id) else {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::StaleTarget,
                        "tab_has_no_live_view",
                        format!("tab {target_tid} does not have an active web view"),
                    ),
                    effects,
                );
            };
            let next_muted = req
                .args
                .get("muted")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| !controller.view_audio_state(view_id).muted);
            let cmd = controller.set_view_muted(view_id, next_muted);
            effects.host_commands.push(cmd);
            effects.sync_mpris_views.push(view_id);
            ActionResponse::ok(
                req,
                json!({
                    "tab_id": target_tid.to_string(),
                    "view_id": view_id.raw(),
                    "muted": next_muted,
                }),
            )
        }

        // --- Library (`bookmark.*`, `bookmarks.*`, `reading_list.*`) ---
        "bookmark.list" => {
            let query = req.args.get("query").and_then(Value::as_str).unwrap_or("");
            let list: Vec<Value> = controller
                .saved_bookmarks()
                .into_iter()
                .filter(|bm| {
                    query.is_empty()
                        || bm
                            .title
                            .to_ascii_lowercase()
                            .contains(&query.to_ascii_lowercase())
                        || bm
                            .url
                            .to_ascii_lowercase()
                            .contains(&query.to_ascii_lowercase())
                        || bm
                            .path_tags
                            .to_ascii_lowercase()
                            .contains(&query.to_ascii_lowercase())
                })
                .map(|bm| {
                    json!({
                        "id": bm.id.to_string(),
                        "url": bm.url,
                        "canonical_url": bm.canonical_url,
                        "title": bm.title,
                        "path_tags": bm.path_tags,
                    })
                })
                .collect();
            ActionResponse::ok(req, json!({ "bookmarks": list }))
        }
        "bookmark.import" | "bookmarks.import_html" => {
            let res = if let Some(html) = req.args.get("html").and_then(Value::as_str) {
                controller.import_bookmarks_html(html)
            } else if let Some(path) = req.args.get("path").and_then(Value::as_str) {
                controller.import_bookmarks_html_from_path(Path::new(path))
            } else {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "bookmarks.import_html requires 'path' or 'html'",
                    ),
                    effects,
                );
            };
            match res {
                Ok(outcome) => {
                    effects.toast = Some(format!(
                        "Imported {} bookmarks ({} updated)",
                        outcome.inserted_count, outcome.updated_count
                    ));
                    ActionResponse::ok(
                        req,
                        json!({
                            "inserted": outcome.inserted_count,
                            "updated": outcome.updated_count,
                            "skipped": outcome.skipped.len(),
                        }),
                    )
                }
                Err(err) => ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "bookmark_import_failed",
                    err.to_string(),
                ),
            }
        }
        "bookmark.export" | "bookmarks.export_html" => {
            if let Some(out_path) = req
                .args
                .get("out")
                .or_else(|| req.args.get("path"))
                .and_then(Value::as_str)
            {
                match controller.export_bookmarks_html_to_path(Path::new(out_path)) {
                    Ok(bytes) => {
                        effects.toast = Some(format!("Exported bookmarks to {out_path}"));
                        ActionResponse::ok(req, json!({ "path": out_path, "bytes": bytes }))
                    }
                    Err(err) => ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "bookmark_export_failed",
                        err.to_string(),
                    ),
                }
            } else {
                match controller.export_bookmarks_html() {
                    Ok(html) => ActionResponse::ok(req, json!({ "html": html })),
                    Err(err) => ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "bookmark_export_failed",
                        err.to_string(),
                    ),
                }
            }
        }
        "reading_list.list" => {
            let items: Vec<Value> = controller
                .list_reading_list_entries(&ReadingListFilter::default())
                .into_iter()
                .map(|entry| {
                    json!({
                        "id": entry.id.to_string(),
                        "title": entry.title,
                        "url": entry.url,
                        "site": entry.site,
                        "status": entry.status.as_str(),
                        "word_count": entry.word_count,
                        "reading_minutes": entry.reading_minutes,
                        "file_path": entry.file_path.display().to_string(),
                    })
                })
                .collect();
            ActionResponse::ok(req, json!({ "items": items }))
        }

        // --- Routing (`route.test`, `route.list`) ---
        "route.test" => {
            let Some(url) = req.args.get("url").and_then(Value::as_str) else {
                return (
                    ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "missing_parameter",
                        "route.test requires string parameter 'url'",
                    ),
                    effects,
                );
            };
            let source_app = req
                .args
                .get("source_app")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let engine = build_routing_engine(config, config_dir);
            let mut ext_req = ExternalLinkRequest::new(url);
            if let Some(app) = source_app {
                ext_req = ext_req.with_source_app(app);
            } else {
                ext_req = HyprlandClient::discover().enrich_external_link_request(ext_req);
            }
            let ctx = omasium_routing::RoutingContext::from_browser_state(controller.state());
            match engine.evaluate_external_link(&ext_req, &ctx) {
                Ok(expl) => ActionResponse::ok(
                    req,
                    serde_json::to_value(&expl).unwrap_or_else(|_| json!({})),
                ),
                Err(err) => ActionResponse::err(
                    req,
                    ActionStatus::Unsupported,
                    "route_test_failed",
                    err.to_string(),
                ),
            }
        }
        "route.list" => {
            let engine = build_routing_engine(config, config_dir);
            let rules = engine.effective_rules();
            ActionResponse::ok(
                req,
                json!({ "rules": serde_json::to_value(rules).unwrap_or_else(|_| json!([])) }),
            )
        }
        // --- Tab & Rail Folder Organization (`organization.snapshot`, `folder.*`, `organization.apply`, `organization.undo`) ---
        "organization.snapshot" => dispatch_live_organization_snapshot(caller, req, controller),
        "folder.create" => dispatch_live_folder_create(caller, req, controller, &mut effects),
        "folder.rename" => dispatch_live_folder_rename(caller, req, controller, &mut effects),
        "folder.move" => dispatch_live_folder_move(caller, req, controller, &mut effects),
        "folder.reorder" => dispatch_live_folder_reorder(caller, req, controller, &mut effects),
        "folder.toggle" => dispatch_live_folder_toggle(caller, req, controller, &mut effects),
        "organization.apply" => dispatch_live_organization_apply(
            caller,
            external_access.client_key.as_deref(),
            req,
            controller,
            client_org_batches,
            &mut effects,
        ),
        "organization.undo" => dispatch_live_organization_undo(
            caller,
            external_access.client_key.as_deref(),
            req,
            controller,
            client_org_batches,
            &mut effects,
        ),

        "auth.passkey_check" => {
            let env = omasium_webauthn::check_linux_passkey_environment();
            ActionResponse::ok(req, serde_json::to_value(env).unwrap_or_else(|_| json!({})))
        }

        other => ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "unknown_or_unwired_action",
            format!("action '{other}' is not wired in this build"),
        ),
    };

    (resp, effects)
}

fn is_forbidden_passkey_ipc_action(action: &str) -> bool {
    let lower = action.trim().to_ascii_lowercase();
    if lower == "auth.passkey_check" {
        return false;
    }
    lower.starts_with("passkey.")
        || lower.starts_with("webauthn.")
        || lower.starts_with("auth.passkey")
}

pub(crate) fn window_summary(controller: &ShellController, panel: &RightPanelState) -> Value {
    let wid = controller.window_id();
    json!({
                        "window_id": wid.to_string(),
                        "tab_count": controller.tab_count(),
                        "active_tab_id": controller.active_tab_id().map(|t| t.to_string()),
                        "rail_folded": controller.rail_folded(),
                        "workspace": controller.workspace_chip_label(),
                        "right_panel_open": panel.open,
                        "right_panel_tab": panel_tab_key(panel.active_tab),
    })
}

pub(crate) fn tab_summaries(controller: &ShellController) -> Vec<Value> {
    workspace_tabs(controller, controller.window_id())
}

pub(crate) fn workspace_tabs(
    controller: &ShellController,
    id: omasium_core::WindowId,
) -> Vec<Value> {
    let active_id = controller.active_tab_id();
    let default_ws_name = controller.active_profile_name();
    controller
        .state()
        .window(id)
        .map(|w| {
            let workspace_name = if w.is_private() {
                "Private".to_owned()
            } else if let Some(ws_id) = w.workspace_id {
                controller
                    .state()
                    .workspace(ws_id)
                    .map(|ws| ws.name.clone())
                    .unwrap_or_else(|| default_ws_name.clone())
            } else {
                default_ws_name.clone()
            };
            w.tabs
                .iter()
                .enumerate()
                .filter_map(|(idx, &tid)| {
                    let tab = controller.tab(tid)?;
                    let audio = tab
                        .view_id
                        .map(|vid| controller.view_audio_state(vid))
                        .unwrap_or_default();
                    let shield = tab
                        .view_id
                        .and_then(|vid| controller.view_shield_status(vid));
                    let folder_id = controller.state().effective_tab_folder(tid);
                    Some(json!({
                        "index": idx,
                        "tab_id": tid.to_string(),
                        "window_id": tab.window_id.to_string(),
                        "workspace_id": w.workspace_id.map(|ws| ws.to_string()),
                        "workspace_name": workspace_name,
                        "workspace_active": id == controller.window_id(),
                        "folder_id": folder_id.map(|f| f.to_string()),
                        "pin_id": tab.pin_id.map(|p| p.to_string()),
                        "url": tab.current_url,
                        "title": tab.title,
                        "is_active": active_id == Some(tid),
                        "is_private": tab.is_private,
                        "is_pinned": tab.is_pinned(),
                        "is_loading": tab.is_loading,
                        "audible": audio.audible,
                        "muted": audio.muted,
                        "view_id": tab.view_id.map(ViewId::raw),
                        "shield_mode": shield.map(|s| s.mode.as_str()),
                        "shield_blocked_count": shield.map_or(0, |s| s.blocked_count),
                    }))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn sanitize_external_url(raw: &str) -> String {
    omasium_automation::redact_url_origin_path(raw)
}

fn sanitize_external_title(raw: &str) -> String {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        omasium_automation::redact_url_origin_path(raw)
    } else {
        raw.to_owned()
    }
}

fn folder_kind_str(kind: FolderKind) -> &'static str {
    match kind {
        FolderKind::Pinned => "pinned",
        FolderKind::Stashed => "stashed",
        FolderKind::Dynamic => "dynamic",
    }
}

fn window_visible_to_organize(
    caller: &CallerIdentity,
    controller: &ShellController,
    win: &omasium_core::Window,
) -> bool {
    if win.is_private() {
        return false;
    }
    if caller.is_owner() {
        return true;
    }
    let active_profile = controller.active_profile_id();
    if let Some(ws_id) = win.workspace_id
        && let Some(ws) = controller.state().workspace(ws_id)
        && let Some(assigned) = ws.assigned_profile_id
    {
        return assigned == active_profile;
    }
    win.tabs.is_empty()
        || win.tabs.iter().any(|tid| {
            controller
                .tab(*tid)
                .is_some_and(|t| !t.is_private && t.profile_id == active_profile)
        })
}

fn window_workspace_name(controller: &ShellController, win: &omasium_core::Window) -> String {
    if win.is_private() {
        "Private".to_owned()
    } else if let Some(ws_id) = win.workspace_id {
        controller
            .state()
            .workspace(ws_id)
            .map(|ws| ws.name.clone())
            .unwrap_or_else(|| controller.active_profile_name())
    } else {
        controller.active_profile_name()
    }
}

fn scope_visible_to_organize(
    caller: &CallerIdentity,
    controller: &ShellController,
    scope: OrgScope,
) -> bool {
    match scope {
        OrgScope::Window(wid) => controller
            .state()
            .window(wid)
            .is_some_and(|w| window_visible_to_organize(caller, controller, w)),
        OrgScope::Workspace(ws_id) => {
            if caller.is_owner() {
                return controller.state().workspace(ws_id).is_some();
            }
            let Some(ws) = controller.state().workspace(ws_id) else {
                return false;
            };
            let active_profile = controller.active_profile_id();
            if let Some(assigned) = ws.assigned_profile_id {
                return assigned == active_profile;
            }
            controller.state().windows().into_iter().any(|w| {
                w.workspace_id == Some(ws_id) && window_visible_to_organize(caller, controller, w)
            })
        }
    }
}

fn resolve_live_org_scope(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &ShellController,
    window_override: Option<&str>,
    workspace_override: Option<&str>,
) -> Result<OrgScope, Box<ActionResponse>> {
    if let Some(ws_raw) = workspace_override
        .or(req.target.workspace_id.as_deref())
        .or_else(|| req.args.get("workspace_id").and_then(Value::as_str))
        .or_else(|| req.args.get("workspace").and_then(Value::as_str))
    {
        if ws_raw.eq_ignore_ascii_case("private") {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::Denied,
                "private_window_forbidden",
                "Private windows and tabs cannot be organized by external clients",
            )));
        }
        let ws_id = if let Ok(id) = WorkspaceId::from_str(ws_raw) {
            Some(id)
        } else {
            controller
                .state()
                .workspaces()
                .into_iter()
                .find(|ws| ws.name.eq_ignore_ascii_case(ws_raw))
                .map(|ws| ws.id)
        };
        if let Some(id) = ws_id {
            let scope = OrgScope::Workspace(id);
            if !scope_visible_to_organize(caller, controller, scope) {
                return Err(Box::new(ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "wrong_profile",
                    "Requested workspace is outside the approved profile",
                )));
            }
            return Ok(scope);
        }
        if (ws_raw.eq_ignore_ascii_case(&controller.active_profile_name())
            || ws_raw.eq_ignore_ascii_case("main")
            || ws_raw.eq_ignore_ascii_case("default"))
            && let Some(win) = controller
                .state()
                .windows()
                .into_iter()
                .find(|w| w.workspace_id.is_none() && !w.is_private())
        {
            let scope = OrgScope::Window(win.id);
            if !scope_visible_to_organize(caller, controller, scope) {
                return Err(Box::new(ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "wrong_profile",
                    "Requested workspace is outside the approved profile",
                )));
            }
            return Ok(scope);
        }
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "unknown_workspace",
            format!("unknown workspace '{ws_raw}'"),
        )));
    }

    if let Some(win_raw) = window_override
        .or(req.target.window_id.as_deref())
        .or_else(|| req.args.get("window_id").and_then(Value::as_str))
    {
        let Ok(wid) = WindowId::from_str(win_raw) else {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "invalid_window_id",
                format!("malformed window_id '{win_raw}'"),
            )));
        };
        let Some(win) = controller.state().window(wid) else {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "unknown_window",
                format!("window {wid} does not exist"),
            )));
        };
        if win.is_private() {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::Denied,
                "private_window_forbidden",
                "Private windows cannot be organized",
            )));
        }
        if !window_visible_to_organize(caller, controller, win) {
            return Err(Box::new(ActionResponse::err(
                req,
                ActionStatus::Denied,
                "wrong_profile",
                "Target window is outside the approved profile",
            )));
        }
        return Ok(win
            .workspace_id
            .map(OrgScope::Workspace)
            .unwrap_or(OrgScope::Window(wid)));
    }

    if controller.is_private_workspace_active() {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::Denied,
            "private_window_forbidden",
            "Private windows cannot be organized",
        )));
    }
    Ok(controller.active_org_scope())
}

fn resolve_live_folder_id(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &ShellController,
) -> Result<FolderId, Box<ActionResponse>> {
    let raw = req
        .target
        .folder_id
        .as_deref()
        .or_else(|| req.args.get("folder_id").and_then(Value::as_str))
        .ok_or_else(|| {
            Box::new(ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "missing_parameter",
                "missing target folder_id",
            ))
        })?;
    let fid = FolderId::from_str(raw).map_err(|_| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "invalid_folder_id",
            format!("malformed folder_id '{raw}'"),
        ))
    })?;
    let folder = controller.folder(fid).ok_or_else(|| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "unknown_folder",
            format!("folder {fid} does not exist"),
        ))
    })?;
    if !scope_visible_to_organize(caller, controller, folder.scope) {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::Denied,
            "wrong_profile",
            "Target folder is outside the approved profile",
        )));
    }
    Ok(fid)
}

fn folder_metadata_json(
    controller: &ShellController,
    folder: &omasium_core::Folder,
    depth: u8,
    index: usize,
    window_id: Option<WindowId>,
    workspace_id: Option<WorkspaceId>,
    workspace_name: &str,
) -> Value {
    json!({
        "folder_id": folder.id.to_string(),
        "window_id": window_id.map(|w| w.to_string()),
        "workspace_id": workspace_id.map(|w| w.to_string()),
        "workspace_name": workspace_name,
        "parent_folder_id": folder.parent_folder_id.map(|p| p.to_string()),
        "title": folder.title,
        "kind": folder_kind_str(folder.kind),
        "collapsed": folder.collapsed,
        "depth": depth,
        "index": index,
        "child_folder_ids": folder.child_folders.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "tab_ids": folder.tabs.iter().filter(|tid| controller.tab(**tid).is_some_and(|t| !t.is_private)).map(ToString::to_string).collect::<Vec<_>>(),
        "pin_ids": folder.pins.iter().map(ToString::to_string).collect::<Vec<_>>(),
    })
}

fn dispatch_live_organization_snapshot(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &ShellController,
) -> ActionResponse {
    let filter_window = req
        .target
        .window_id
        .as_deref()
        .or_else(|| req.args.get("window_id").and_then(Value::as_str));
    let filter_workspace = req
        .target
        .workspace_id
        .as_deref()
        .or_else(|| req.args.get("workspace_id").and_then(Value::as_str))
        .or_else(|| req.args.get("workspace").and_then(Value::as_str));

    if filter_workspace.is_some_and(|w| w.eq_ignore_ascii_case("private")) {
        return ActionResponse::err(
            req,
            ActionStatus::Denied,
            "private_window_forbidden",
            "Private windows are strictly excluded from organization.snapshot",
        );
    }
    let filter_win_id = if let Some(raw) = filter_window {
        let Ok(wid) = WindowId::from_str(raw) else {
            return ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "invalid_window_id",
                format!("malformed window_id '{raw}'"),
            );
        };
        if controller
            .state()
            .window(wid)
            .is_some_and(|w| w.is_private())
        {
            return ActionResponse::err(
                req,
                ActionStatus::Denied,
                "private_window_forbidden",
                "Private windows are strictly excluded from organization.snapshot",
            );
        }
        Some(wid)
    } else {
        None
    };

    let active_profile = controller.active_profile_id();
    let active_win_id = controller.window_id();
    let is_external = !caller.is_owner();

    let visible_windows: Vec<&omasium_core::Window> = controller
        .state()
        .windows()
        .into_iter()
        .filter(|w| window_visible_to_organize(caller, controller, w))
        .filter(|w| filter_win_id.is_none_or(|fw| w.id == fw))
        .filter(|w| {
            let Some(fws) = filter_workspace else {
                return true;
            };
            if let Ok(ws_id) = WorkspaceId::from_str(fws) {
                w.workspace_id == Some(ws_id)
            } else {
                window_workspace_name(controller, w).eq_ignore_ascii_case(fws)
                    || (w.workspace_id.is_none()
                        && (fws.eq_ignore_ascii_case("main")
                            || fws.eq_ignore_ascii_case("default")))
            }
        })
        .collect();

    let mut windows_json = Vec::new();
    let mut workspaces_json = Vec::new();
    let mut folders_json = Vec::new();
    let mut pins_json = Vec::new();
    let mut seen_scopes = std::collections::BTreeSet::new();

    for win in &visible_windows {
        let ws_name = window_workspace_name(controller, win);
        let scope = win
            .workspace_id
            .map(OrgScope::Workspace)
            .unwrap_or(OrgScope::Window(win.id));

        let mut tabs = Vec::new();
        for (idx, &tid) in win.tabs.iter().enumerate() {
            let Some(tab) = controller.tab(tid) else {
                continue;
            };
            if tab.is_private || (is_external && tab.profile_id != active_profile) {
                continue;
            }
            let folder_id = controller.state().effective_tab_folder(tid);
            let url = if is_external {
                sanitize_external_url(&tab.current_url)
            } else {
                tab.current_url.clone()
            };
            let title = if is_external {
                sanitize_external_title(&tab.title)
            } else {
                tab.title.clone()
            };
            tabs.push(json!({
                "index": idx,
                "tab_id": tid.to_string(),
                "window_id": win.id.to_string(),
                "workspace_id": win.workspace_id.map(|ws| ws.to_string()),
                "workspace_name": ws_name,
                "folder_id": folder_id.map(|f| f.to_string()),
                "pin_id": tab.pin_id.map(|p| p.to_string()),
                "title": title,
                "url": url,
                "origin": omasium_automation::redact_url_origin(&tab.current_url),
                "is_active": controller.active_tab_id() == Some(tid),
                "is_pinned": tab.is_pinned(),
                "tier": tab.tier(),
                "split_pair_id": tab.split_pair_id.map(|p| p.to_string()),
            }));
        }

        workspaces_json.push(json!({
            "workspace_id": win.workspace_id.map(|ws| ws.to_string()),
            "name": ws_name,
            "window_id": win.id.to_string(),
            "is_active": win.id == active_win_id,
            "tab_count": tabs.len(),
        }));

        windows_json.push(json!({
            "window_id": win.id.to_string(),
            "workspace_id": win.workspace_id.map(|ws| ws.to_string()),
            "workspace_name": ws_name,
            "is_active": win.id == active_win_id,
            "tabs": tabs,
        }));

        if seen_scopes.insert(scope) {
            for (idx, folder) in controller
                .state()
                .top_level_folders(scope)
                .into_iter()
                .enumerate()
            {
                folders_json.push(folder_metadata_json(
                    controller,
                    folder,
                    1,
                    idx,
                    Some(win.id),
                    win.workspace_id,
                    &ws_name,
                ));
                for (cidx, &child_id) in folder.child_folders.iter().enumerate() {
                    if let Some(child) = controller.folder(child_id) {
                        folders_json.push(folder_metadata_json(
                            controller,
                            child,
                            2,
                            cidx,
                            Some(win.id),
                            win.workspace_id,
                            &ws_name,
                        ));
                    }
                }
            }
            for pin in controller.state().pins_in_scope(scope) {
                if is_external && pin.profile_id != active_profile {
                    continue;
                }
                pins_json.push(json!({
                    "pin_id": pin.id.to_string(),
                    "folder_id": pin.folder_id.map(|f| f.to_string()),
                    "window_id": win.id.to_string(),
                    "workspace_id": win.workspace_id.map(|ws| ws.to_string()),
                    "title": if is_external { sanitize_external_title(&pin.title) } else { pin.title.clone() },
                    "home_url": if is_external { sanitize_external_url(&pin.home_url) } else { pin.home_url.clone() },
                    "current_url": if is_external { sanitize_external_url(&pin.current_url) } else { pin.current_url.clone() },
                    "tab_id": pin.tab_id.map(|t| t.to_string()),
                    "is_cold": pin.is_cold(),
                }));
            }
        }
    }

    // Also include any non-private workspaces in scope that do not yet have an open Window.
    if filter_win_id.is_none() {
        for ws in controller.state().workspaces() {
            if is_external && ws.assigned_profile_id.is_some_and(|p| p != active_profile) {
                continue;
            }
            let scope = OrgScope::Workspace(ws.id);
            if seen_scopes.contains(&scope) {
                continue;
            }
            if let Some(fws) = filter_workspace {
                let matches = if let Ok(ws_id) = WorkspaceId::from_str(fws) {
                    ws.id == ws_id
                } else {
                    ws.name.eq_ignore_ascii_case(fws)
                };
                if !matches {
                    continue;
                }
            }
            seen_scopes.insert(scope);
            workspaces_json.push(json!({
                "workspace_id": ws.id.to_string(),
                "name": ws.name,
                "window_id": Value::Null,
                "is_active": false,
                "tab_count": 0,
            }));
            for (idx, folder) in controller
                .state()
                .top_level_folders(scope)
                .into_iter()
                .enumerate()
            {
                folders_json.push(folder_metadata_json(
                    controller,
                    folder,
                    1,
                    idx,
                    None,
                    Some(ws.id),
                    &ws.name,
                ));
                for (cidx, &child_id) in folder.child_folders.iter().enumerate() {
                    if let Some(child) = controller.folder(child_id) {
                        folders_json.push(folder_metadata_json(
                            controller,
                            child,
                            2,
                            cidx,
                            None,
                            Some(ws.id),
                            &ws.name,
                        ));
                    }
                }
            }
            for pin in controller.state().pins_in_scope(scope) {
                if is_external && pin.profile_id != active_profile {
                    continue;
                }
                pins_json.push(json!({
                    "pin_id": pin.id.to_string(),
                    "folder_id": pin.folder_id.map(|f| f.to_string()),
                    "window_id": Value::Null,
                    "workspace_id": ws.id.to_string(),
                    "title": if is_external { sanitize_external_title(&pin.title) } else { pin.title.clone() },
                    "home_url": if is_external { sanitize_external_url(&pin.home_url) } else { pin.home_url.clone() },
                    "current_url": if is_external { sanitize_external_url(&pin.current_url) } else { pin.current_url.clone() },
                    "tab_id": pin.tab_id.map(|t| t.to_string()),
                    "is_cold": pin.is_cold(),
                }));
            }
        }
    }

    let global_pins: Vec<Value> = controller
        .state()
        .global_pins()
        .iter()
        .filter(|gp| !is_external || gp.profile_id == active_profile)
        .map(|gp| {
            json!({
                "pin_id": gp.id.to_string(),
                "title": if is_external { sanitize_external_title(&gp.title) } else { gp.title.clone() },
                "home_url": if is_external { sanitize_external_url(&gp.home_url) } else { gp.home_url.clone() },
                "current_url": if is_external { sanitize_external_url(&gp.current_url) } else { gp.current_url.clone() },
                "tab_id": gp.tab_id.map(|t| t.to_string()),
                "is_cold": gp.is_cold(),
            })
        })
        .collect();

    let active_ws_id = controller.active_workspace_id();
    let active_ws_name = controller.workspace_chip_label();
    ActionResponse::ok(
        req,
        json!({
            "active_window_id": active_win_id.to_string(),
            "active_workspace_id": active_ws_id.map(|w| w.to_string()),
            "active_workspace_name": active_ws_name,
            "workspaces": workspaces_json,
            "windows": windows_json,
            "folders": folders_json,
            "pins": pins_json,
            "global_pins": global_pins,
        }),
    )
}

fn parse_folder_kind(args: &Value, inherited: Option<FolderKind>) -> Result<FolderKind, String> {
    if let Some(raw) = args.get("kind").and_then(Value::as_str) {
        return match raw.trim().to_ascii_lowercase().as_str() {
            "dynamic" | "tabs" | "tab" => Ok(FolderKind::Dynamic),
            "pinned" => Ok(FolderKind::Pinned),
            "stashed" => Ok(FolderKind::Stashed),
            other => Err(format!(
                "unknown folder kind '{other}' (expected 'dynamic', 'pinned', or 'stashed')"
            )),
        };
    }
    if let Some(pinned) = args.get("pinned").and_then(Value::as_bool) {
        return Ok(if pinned {
            FolderKind::Pinned
        } else {
            FolderKind::Dynamic
        });
    }
    Ok(inherited.unwrap_or(FolderKind::Dynamic))
}

fn dispatch_live_folder_create(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &mut ShellController,
    effects: &mut BrokerUiEffects,
) -> ActionResponse {
    let Some(title) = req.args.get("title").and_then(Value::as_str) else {
        return ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "missing_parameter",
            "folder.create requires string parameter 'title'",
        );
    };
    let parent = match req.args.get("parent_folder_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match FolderId::from_str(raw) {
            Ok(id) => Some(id),
            Err(_) => {
                return ActionResponse::err(
                    req,
                    ActionStatus::StaleTarget,
                    "invalid_folder_id",
                    format!("malformed parent_folder_id '{raw}'"),
                );
            }
        },
        Some(_) => {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "invalid_parameter",
                "parent_folder_id must be a FolderId string or null",
            );
        }
    };
    let (scope, inherited_kind) = if let Some(pid) = parent {
        let Some(pf) = controller.folder(pid) else {
            return ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "unknown_folder",
                format!("parent folder {pid} does not exist"),
            );
        };
        if !scope_visible_to_organize(caller, controller, pf.scope) {
            return ActionResponse::err(
                req,
                ActionStatus::Denied,
                "wrong_profile",
                "Parent folder is outside the approved profile",
            );
        }
        (pf.scope, Some(pf.kind))
    } else {
        match resolve_live_org_scope(caller, req, controller, None, None) {
            Ok(s) => (s, None),
            Err(resp) => return *resp,
        }
    };
    let kind = match parse_folder_kind(&req.args, inherited_kind) {
        Ok(k) => k,
        Err(msg) => {
            return ActionResponse::err(req, ActionStatus::Unsupported, "invalid_parameter", msg);
        }
    };
    let collapsed = req
        .args
        .get("collapsed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match controller.create_folder_in_scope(scope, parent, title, kind, collapsed) {
        Ok(fid) => {
            effects.save_session = true;
            let folder = controller.folder(fid).expect("created folder exists");
            let depth = controller.state().folder_depth(fid).unwrap_or(1);
            let index = if let Some(pid) = parent {
                controller
                    .folder(pid)
                    .and_then(|p| p.child_folders.iter().position(|&id| id == fid))
                    .unwrap_or(0)
            } else {
                controller
                    .state()
                    .top_level_folders(scope)
                    .iter()
                    .position(|f| f.id == fid)
                    .unwrap_or(0)
            };
            let (win_id, ws_id, ws_name) = match scope {
                OrgScope::Window(wid) => {
                    let name = controller
                        .state()
                        .window(wid)
                        .map(|w| window_workspace_name(controller, w))
                        .unwrap_or_else(|| controller.active_profile_name());
                    (Some(wid), None, name)
                }
                OrgScope::Workspace(ws) => {
                    let wid = controller
                        .state()
                        .windows()
                        .into_iter()
                        .find(|w| w.workspace_id == Some(ws))
                        .map(|w| w.id);
                    let name = controller
                        .state()
                        .workspace(ws)
                        .map(|w| w.name.clone())
                        .unwrap_or_else(|| controller.active_profile_name());
                    (wid, Some(ws), name)
                }
            };
            ActionResponse::ok(
                req,
                folder_metadata_json(controller, folder, depth, index, win_id, ws_id, &ws_name),
            )
        }
        Err(err) => ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "folder_create_failed",
            err.to_string(),
        ),
    }
}

fn dispatch_live_folder_rename(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &mut ShellController,
    effects: &mut BrokerUiEffects,
) -> ActionResponse {
    let fid = match resolve_live_folder_id(caller, req, controller) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let Some(title) = req.args.get("title").and_then(Value::as_str) else {
        return ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "missing_parameter",
            "folder.rename requires string parameter 'title'",
        );
    };
    match controller.rename_folder(fid, title) {
        Ok(()) => {
            effects.save_session = true;
            let actual = controller
                .folder(fid)
                .map(|f| f.title.clone())
                .unwrap_or_else(|| title.trim().to_owned());
            ActionResponse::ok(
                req,
                json!({ "folder_id": fid.to_string(), "title": actual }),
            )
        }
        Err(err) => ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "folder_rename_failed",
            err.to_string(),
        ),
    }
}

fn dispatch_live_folder_move(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &mut ShellController,
    effects: &mut BrokerUiEffects,
) -> ActionResponse {
    let fid = match resolve_live_folder_id(caller, req, controller) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let parent = match req.args.get("parent_folder_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match FolderId::from_str(raw) {
            Ok(pid) => {
                let Some(pf) = controller.folder(pid) else {
                    return ActionResponse::err(
                        req,
                        ActionStatus::StaleTarget,
                        "unknown_folder",
                        format!("parent folder {pid} does not exist"),
                    );
                };
                if !scope_visible_to_organize(caller, controller, pf.scope) {
                    return ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "wrong_profile",
                        "Target parent folder is outside the approved profile",
                    );
                }
                Some(pid)
            }
            Err(_) => {
                return ActionResponse::err(
                    req,
                    ActionStatus::StaleTarget,
                    "invalid_folder_id",
                    format!("malformed parent_folder_id '{raw}'"),
                );
            }
        },
        Some(_) => {
            return ActionResponse::err(
                req,
                ActionStatus::Unsupported,
                "invalid_parameter",
                "parent_folder_id must be a FolderId string or null",
            );
        }
    };
    match controller.move_folder(fid, parent) {
        Ok(()) => {
            effects.save_session = true;
            ActionResponse::ok(
                req,
                json!({
                    "folder_id": fid.to_string(),
                    "parent_folder_id": parent.map(|p| p.to_string()),
                    "depth": controller.state().folder_depth(fid).unwrap_or(1),
                }),
            )
        }
        Err(err) => ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "folder_move_failed",
            err.to_string(),
        ),
    }
}

fn dispatch_live_folder_reorder(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &mut ShellController,
    effects: &mut BrokerUiEffects,
) -> ActionResponse {
    let fid = match resolve_live_folder_id(caller, req, controller) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let Some(index) = req.args.get("index").and_then(Value::as_u64) else {
        return ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "missing_parameter",
            "folder.reorder requires integer parameter 'index'",
        );
    };
    match controller.reorder_folder(fid, index as usize) {
        Ok(final_index) => {
            effects.save_session = true;
            ActionResponse::ok(
                req,
                json!({ "folder_id": fid.to_string(), "index": final_index }),
            )
        }
        Err(err) => ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "folder_reorder_failed",
            err.to_string(),
        ),
    }
}

fn dispatch_live_folder_toggle(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &mut ShellController,
    effects: &mut BrokerUiEffects,
) -> ActionResponse {
    let fid = match resolve_live_folder_id(caller, req, controller) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let res = match req.args.get("collapsed").and_then(Value::as_bool) {
        Some(c) => controller.set_folder_collapsed(fid, c).map(|()| c),
        None => controller.toggle_folder(fid),
    };
    match res {
        Ok(collapsed) => {
            effects.save_session = true;
            ActionResponse::ok(
                req,
                json!({ "folder_id": fid.to_string(), "collapsed": collapsed }),
            )
        }
        Err(err) => ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "folder_toggle_failed",
            err.to_string(),
        ),
    }
}

fn parse_folder_or_ref(
    val: &Value,
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &ShellController,
    known_refs: &std::collections::BTreeSet<String>,
) -> Result<(Option<FolderId>, Option<String>), Box<ActionResponse>> {
    if val.is_null() {
        return Ok((None, None));
    }
    let Some(raw) = val.as_str() else {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "invalid_folder_id",
            "folder reference must be a FolderId string, intra-batch ref, or null",
        )));
    };
    if let Some(stripped) = raw.strip_prefix("ref:") {
        if known_refs.contains(stripped) {
            return Ok((None, Some(stripped.to_owned())));
        }
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "unknown_folder_ref",
            format!("unknown intra-batch folder ref '{raw}'"),
        )));
    }
    if known_refs.contains(raw) {
        return Ok((None, Some(raw.to_owned())));
    }
    let fid = FolderId::from_str(raw).map_err(|_| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "invalid_folder_id",
            format!("malformed folder_id or unknown ref '{raw}'"),
        ))
    })?;
    let folder = controller.folder(fid).ok_or_else(|| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "unknown_folder",
            format!("folder {fid} does not exist"),
        ))
    })?;
    if !scope_visible_to_organize(caller, controller, folder.scope) {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::Denied,
            "wrong_profile",
            "Target folder is outside the approved profile",
        )));
    }
    Ok((Some(fid), None))
}

fn validate_organize_tab(
    caller: &CallerIdentity,
    req: &ActionRequest,
    controller: &ShellController,
    raw: &str,
) -> Result<(TabId, WindowId), Box<ActionResponse>> {
    let tid = TabId::from_str(raw).map_err(|_| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "invalid_tab_id",
            format!("malformed tab_id '{raw}'"),
        ))
    })?;
    let tab = controller.tab(tid).ok_or_else(|| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "unknown_tab",
            format!("tab {tid} does not exist"),
        ))
    })?;
    if tab.is_private
        || controller
            .state()
            .window(tab.window_id)
            .is_some_and(|w| w.is_private())
    {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::Denied,
            "private_tab_forbidden",
            "Private tabs cannot be organized",
        )));
    }
    if !caller.is_owner() && tab.profile_id != controller.active_profile_id() {
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::Denied,
            "wrong_profile",
            "Target tab is outside the approved profile",
        )));
    }
    Ok((tid, tab.window_id))
}

fn dispatch_live_organization_apply(
    caller: &CallerIdentity,
    client_key: Option<&str>,
    req: &ActionRequest,
    controller: &mut ShellController,
    client_org_batches: &mut BTreeMap<BatchId, String>,
    effects: &mut BrokerUiEffects,
) -> ActionResponse {
    let label = req
        .args
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("organization.apply")
        .to_owned();
    let dry_run = req.dry_run
        || req
            .args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let Some(ops_arr) = req.args.get("ops").and_then(Value::as_array) else {
        return ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "missing_parameter",
            "organization.apply requires array parameter 'ops'",
        );
    };
    if ops_arr.is_empty() {
        return ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "empty_ops",
            "organization.apply requires at least one operation in 'ops'",
        );
    }

    let default_scope = match resolve_live_org_scope(caller, req, controller, None, None) {
        Ok(s) => s,
        Err(resp) => return *resp,
    };
    let mut steps = Vec::with_capacity(ops_arr.len());
    let mut known_refs = std::collections::BTreeSet::new();
    let mut ref_kinds: BTreeMap<String, FolderKind> = BTreeMap::new();
    let mut ref_scopes: BTreeMap<String, OrgScope> = BTreeMap::new();

    for op_val in ops_arr {
        if let Some(act) = op_val.get("action").and_then(Value::as_str) {
            match act {
                "folder.create" => {
                    let Some(title) = op_val.get("title").and_then(Value::as_str) else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "folder.create op requires 'title'",
                        );
                    };
                    let (parent_id, parent_ref) = match op_val.get("parent_folder_id") {
                        None | Some(Value::Null) => (None, None),
                        Some(v) => {
                            match parse_folder_or_ref(v, caller, req, controller, &known_refs) {
                                Ok(pair) => pair,
                                Err(resp) => return *resp,
                            }
                        }
                    };
                    let (scope, inherited_kind) = if let Some(pid) = parent_id {
                        let pf = controller.folder(pid).expect("validated parent folder");
                        (pf.scope, Some(pf.kind))
                    } else if let Some(pref) = &parent_ref {
                        (
                            ref_scopes.get(pref).copied().unwrap_or(default_scope),
                            ref_kinds.get(pref).copied(),
                        )
                    } else if op_val.get("window_id").is_some()
                        || op_val.get("workspace_id").is_some()
                        || op_val.get("workspace").is_some()
                    {
                        match resolve_live_org_scope(
                            caller,
                            req,
                            controller,
                            op_val.get("window_id").and_then(Value::as_str),
                            op_val
                                .get("workspace_id")
                                .or_else(|| op_val.get("workspace"))
                                .and_then(Value::as_str),
                        ) {
                            Ok(s) => (s, None),
                            Err(resp) => return *resp,
                        }
                    } else {
                        (default_scope, None)
                    };
                    let kind = match parse_folder_kind(op_val, inherited_kind) {
                        Ok(k) => k,
                        Err(msg) => {
                            return ActionResponse::err(
                                req,
                                ActionStatus::Unsupported,
                                "invalid_parameter",
                                msg,
                            );
                        }
                    };
                    let collapsed = op_val
                        .get("collapsed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let ref_name = op_val
                        .get("ref")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    if let Some(ref r) = ref_name {
                        if !known_refs.insert(r.clone()) {
                            return ActionResponse::err(
                                req,
                                ActionStatus::Unsupported,
                                "duplicate_folder_ref",
                                format!("duplicate folder ref '{r}' in organization.apply batch"),
                            );
                        }
                        ref_kinds.insert(r.clone(), kind);
                        ref_scopes.insert(r.clone(), scope);
                    }
                    steps.push(OrgBatchStep::CreateFolder {
                        scope,
                        parent_folder_id: parent_id,
                        parent_ref,
                        title: title.to_owned(),
                        kind,
                        collapsed,
                        ref_name,
                    });
                }
                "folder.rename" => {
                    let Some(fval) = op_val.get("folder_id").or_else(|| op_val.get("folder"))
                    else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "folder.rename op requires 'folder_id'",
                        );
                    };
                    let (folder_id, folder_ref) =
                        match parse_folder_or_ref(fval, caller, req, controller, &known_refs) {
                            Ok(pair) if pair.0.is_some() || pair.1.is_some() => pair,
                            Ok(_) => {
                                return ActionResponse::err(
                                    req,
                                    ActionStatus::Unsupported,
                                    "missing_parameter",
                                    "folder.rename op requires non-null 'folder_id'",
                                );
                            }
                            Err(resp) => return *resp,
                        };
                    let Some(title) = op_val.get("title").and_then(Value::as_str) else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "folder.rename op requires 'title'",
                        );
                    };
                    steps.push(OrgBatchStep::RenameFolder {
                        folder_id,
                        folder_ref,
                        new_title: title.to_owned(),
                    });
                }
                "folder.move" => {
                    let Some(fval) = op_val.get("folder_id").or_else(|| op_val.get("folder"))
                    else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "folder.move op requires 'folder_id'",
                        );
                    };
                    let (folder_id, folder_ref) =
                        match parse_folder_or_ref(fval, caller, req, controller, &known_refs) {
                            Ok(pair) if pair.0.is_some() || pair.1.is_some() => pair,
                            Ok(_) => {
                                return ActionResponse::err(
                                    req,
                                    ActionStatus::Unsupported,
                                    "missing_parameter",
                                    "folder.move op requires non-null 'folder_id'",
                                );
                            }
                            Err(resp) => return *resp,
                        };
                    let (new_parent, new_parent_ref) = match op_val.get("parent_folder_id") {
                        None | Some(Value::Null) => (None, None),
                        Some(v) => {
                            match parse_folder_or_ref(v, caller, req, controller, &known_refs) {
                                Ok(pair) => pair,
                                Err(resp) => return *resp,
                            }
                        }
                    };
                    steps.push(OrgBatchStep::MoveFolder {
                        folder_id,
                        folder_ref,
                        new_parent,
                        new_parent_ref,
                    });
                }
                "folder.reorder" => {
                    let Some(fval) = op_val.get("folder_id").or_else(|| op_val.get("folder"))
                    else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "folder.reorder op requires 'folder_id'",
                        );
                    };
                    let (folder_id, folder_ref) =
                        match parse_folder_or_ref(fval, caller, req, controller, &known_refs) {
                            Ok(pair) if pair.0.is_some() || pair.1.is_some() => pair,
                            Ok(_) => {
                                return ActionResponse::err(
                                    req,
                                    ActionStatus::Unsupported,
                                    "missing_parameter",
                                    "folder.reorder op requires non-null 'folder_id'",
                                );
                            }
                            Err(resp) => return *resp,
                        };
                    let Some(idx) = op_val.get("index").and_then(Value::as_u64) else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "folder.reorder op requires integer 'index'",
                        );
                    };
                    steps.push(OrgBatchStep::ReorderFolder {
                        folder_id,
                        folder_ref,
                        new_index: idx as usize,
                    });
                }
                "folder.toggle" => {
                    let Some(fval) = op_val.get("folder_id").or_else(|| op_val.get("folder"))
                    else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "folder.toggle op requires 'folder_id'",
                        );
                    };
                    let (folder_id, folder_ref) =
                        match parse_folder_or_ref(fval, caller, req, controller, &known_refs) {
                            Ok(pair) if pair.0.is_some() || pair.1.is_some() => pair,
                            Ok(_) => {
                                return ActionResponse::err(
                                    req,
                                    ActionStatus::Unsupported,
                                    "missing_parameter",
                                    "folder.toggle op requires non-null 'folder_id'",
                                );
                            }
                            Err(resp) => return *resp,
                        };
                    let collapsed = op_val
                        .get("collapsed")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    steps.push(OrgBatchStep::ToggleFolder {
                        folder_id,
                        folder_ref,
                        collapsed,
                    });
                }
                "tab.move" => {
                    if !caller.is_owner() && op_val.get("window_id").is_some() {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "owner_only_action",
                            "External organize grants may only move tabs into folders, not across windows",
                        );
                    }
                    let Some(tab_raw) = op_val
                        .get("tab_id")
                        .or_else(|| op_val.get("tab"))
                        .and_then(Value::as_str)
                    else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "tab.move op requires 'tab_id'",
                        );
                    };
                    let (tab_id, _) = match validate_organize_tab(caller, req, controller, tab_raw)
                    {
                        Ok(pair) => pair,
                        Err(resp) => return *resp,
                    };
                    let Some(fval) = op_val.get("folder_id").or_else(|| op_val.get("folder"))
                    else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "tab.move op requires 'folder_id' (FolderId, intra-batch ref, or null)",
                        );
                    };
                    let (target_folder, target_folder_ref) =
                        match parse_folder_or_ref(fval, caller, req, controller, &known_refs) {
                            Ok(pair) => pair,
                            Err(resp) => return *resp,
                        };
                    steps.push(OrgBatchStep::MoveTabToFolder {
                        tab_id,
                        target_folder,
                        target_folder_ref,
                    });
                }
                "tab.reorder" => {
                    let Some(tab_raw) = op_val
                        .get("tab_id")
                        .or_else(|| op_val.get("tab"))
                        .and_then(Value::as_str)
                    else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "tab.reorder op requires 'tab_id'",
                        );
                    };
                    let (tab_id, window_id) =
                        match validate_organize_tab(caller, req, controller, tab_raw) {
                            Ok(pair) => pair,
                            Err(resp) => return *resp,
                        };
                    let Some(idx) = op_val.get("index").and_then(Value::as_u64) else {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Unsupported,
                            "missing_parameter",
                            "tab.reorder op requires integer 'index'",
                        );
                    };
                    steps.push(OrgBatchStep::ReorderTab {
                        window_id,
                        tab_id,
                        new_index: idx as usize,
                    });
                }
                other => {
                    return ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "disallowed_batch_op",
                        format!("operation '{other}' is not permitted inside organization.apply"),
                    );
                }
            }
        } else {
            let raw_op: OrgOp = match serde_json::from_value(op_val.clone()) {
                Ok(op) => op,
                Err(err) => {
                    return ActionResponse::err(
                        req,
                        ActionStatus::Unsupported,
                        "invalid_ops",
                        format!("failed to decode organization op: {err}"),
                    );
                }
            };
            // Validate scope, privacy, profile, and external allowlist for raw `OrgOp` values.
            match &raw_op {
                OrgOp::CreateFolder {
                    scope,
                    parent_folder_id,
                    ..
                } => {
                    if !scope_visible_to_organize(caller, controller, *scope) {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "wrong_profile",
                            "Folder scope is Private or outside the approved profile",
                        );
                    }
                    if let Some(pid) = parent_folder_id
                        && controller
                            .folder(*pid)
                            .is_none_or(|f| !scope_visible_to_organize(caller, controller, f.scope))
                    {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "wrong_profile",
                            "Parent folder is unavailable or outside the approved profile",
                        );
                    }
                }
                OrgOp::RenameFolder { folder_id, .. }
                | OrgOp::ReorderFolder { folder_id, .. }
                | OrgOp::ToggleFolder { folder_id, .. } => {
                    if controller
                        .folder(*folder_id)
                        .is_none_or(|f| !scope_visible_to_organize(caller, controller, f.scope))
                    {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "wrong_profile",
                            "Target folder is unavailable or outside the approved profile",
                        );
                    }
                }
                OrgOp::MoveFolder {
                    folder_id,
                    new_parent,
                } => {
                    if controller
                        .folder(*folder_id)
                        .is_none_or(|f| !scope_visible_to_organize(caller, controller, f.scope))
                    {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "wrong_profile",
                            "Target folder is unavailable or outside the approved profile",
                        );
                    }
                    if let Some(pid) = new_parent
                        && controller
                            .folder(*pid)
                            .is_none_or(|f| !scope_visible_to_organize(caller, controller, f.scope))
                    {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "wrong_profile",
                            "Target parent folder is unavailable or outside the approved profile",
                        );
                    }
                }
                OrgOp::MoveTabToFolder {
                    tab_id,
                    target_folder,
                } => {
                    if let Err(resp) =
                        validate_organize_tab(caller, req, controller, &tab_id.to_string())
                    {
                        return *resp;
                    }
                    if let Some(fid) = target_folder
                        && controller
                            .folder(*fid)
                            .is_none_or(|f| !scope_visible_to_organize(caller, controller, f.scope))
                    {
                        return ActionResponse::err(
                            req,
                            ActionStatus::Denied,
                            "wrong_profile",
                            "Target folder is unavailable or outside the approved profile",
                        );
                    }
                }
                OrgOp::ReorderTab {
                    window_id, tab_id, ..
                } => {
                    let (_, tab_win) =
                        match validate_organize_tab(caller, req, controller, &tab_id.to_string()) {
                            Ok(pair) => pair,
                            Err(resp) => return *resp,
                        };
                    if tab_win != *window_id {
                        return ActionResponse::err(
                            req,
                            ActionStatus::StaleTarget,
                            "window_mismatch",
                            "Tab does not belong to the specified window",
                        );
                    }
                }
                OrgOp::DeleteFolder { .. }
                | OrgOp::AddPin { .. }
                | OrgOp::RemovePin { .. }
                | OrgOp::MovePin { .. }
                | OrgOp::PinTab { .. }
                | OrgOp::UnpinTab { .. }
                | OrgOp::QuickStash { .. }
                    if !caller.is_owner() =>
                {
                    return ActionResponse::err(
                        req,
                        ActionStatus::Denied,
                        "disallowed_batch_op",
                        "This organization batch operation requires owner authority",
                    );
                }
                _ => {}
            }
            steps.push(OrgBatchStep::Raw(raw_op));
        }
    }

    match controller.apply_organization_steps(&label, &steps, dry_run) {
        Ok((outcome, refs, fx)) => {
            effects.engine_effects.extend(fx);
            if !dry_run {
                effects.save_session = true;
                if let (Some(bid), Some(ck)) = (outcome.batch_id, client_key) {
                    client_org_batches.insert(bid, ck.to_owned());
                }
            }
            let refs_json: BTreeMap<String, String> =
                refs.into_iter().map(|(k, v)| (k, v.to_string())).collect();
            ActionResponse::ok(
                req,
                json!({
                    "batch_id": outcome.batch_id.map(|b| b.to_string()),
                    "dry_run": outcome.dry_run,
                    "applied_ops": steps.len(),
                    "created_folders": outcome.created_folders.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    "folder_refs": refs_json,
                }),
            )
        }
        Err(err) => ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "organization_apply_failed",
            err.to_string(),
        ),
    }
}

fn dispatch_live_organization_undo(
    caller: &CallerIdentity,
    client_key: Option<&str>,
    req: &ActionRequest,
    controller: &mut ShellController,
    client_org_batches: &mut BTreeMap<BatchId, String>,
    effects: &mut BrokerUiEffects,
) -> ActionResponse {
    let explicit_batch = match req
        .target
        .batch_id
        .as_deref()
        .or_else(|| req.args.get("batch_id").and_then(Value::as_str))
    {
        Some(raw) => match BatchId::from_str(raw) {
            Ok(bid) => Some(bid),
            Err(_) => {
                return ActionResponse::err(
                    req,
                    ActionStatus::StaleTarget,
                    "invalid_batch_id",
                    format!("malformed batch_id '{raw}'"),
                );
            }
        },
        None => None,
    };

    let target_batch = if caller.is_owner() {
        explicit_batch
    } else {
        let Some(ck) = client_key else {
            return ActionResponse::err(
                req,
                ActionStatus::Denied,
                "owner_authority_required",
                "External undo requires an approved client identity",
            );
        };
        if let Some(bid) = explicit_batch {
            if client_org_batches.get(&bid).map(String::as_str) != Some(ck) {
                return ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "batch_not_owned",
                    "External clients may only undo their own organization batches",
                );
            }
            Some(bid)
        } else {
            let owned_latest = controller
                .state()
                .undo_stack()
                .iter()
                .rev()
                .find(|tx| client_org_batches.get(&tx.batch_id).map(String::as_str) == Some(ck))
                .map(|tx| tx.batch_id);
            let Some(bid) = owned_latest else {
                return ActionResponse::err(
                    req,
                    ActionStatus::Denied,
                    "nothing_to_undo",
                    "No organization batch owned by this client is available to undo",
                );
            };
            Some(bid)
        }
    };

    match controller.undo_organization_batch(target_batch) {
        Ok(undone) => {
            client_org_batches.remove(&undone);
            effects.save_session = true;
            ActionResponse::ok(req, json!({ "undone_batch_id": undone.to_string() }))
        }
        Err(err) => ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "organization_undo_failed",
            err.to_string(),
        ),
    }
}

fn panel_tab_key(tab: PanelTab) -> &'static str {
    match tab {
        PanelTab::About => "about",
        PanelTab::Note => "note",
        PanelTab::Read => "read",
        PanelTab::Saved => "saved",
        PanelTab::Agent => "agent",
    }
}

fn parse_panel_tab(raw: &str) -> Result<PanelTab, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "about" => Ok(PanelTab::About),
        "note" => Ok(PanelTab::Note),
        "read" | "reading" => Ok(PanelTab::Read),
        "saved" | "bookmarks" => Ok(PanelTab::Saved),
        "agent" => Ok(PanelTab::Agent),
        other => Err(other.to_owned()),
    }
}

fn parse_download_id_arg(req: &ActionRequest) -> Result<u32, Box<ActionResponse>> {
    let id = req
        .args
        .get("download_id")
        .or_else(|| req.args.get("id"))
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    id.ok_or_else(|| {
        Box::new(ActionResponse::err(
            req,
            ActionStatus::Unsupported,
            "missing_parameter",
            "requires integer parameter 'download_id'",
        ))
    })
}

fn resolve_target_tab_id(
    controller: &ShellController,
    req: &ActionRequest,
    default_to_active: bool,
) -> Result<TabId, Box<ActionResponse>> {
    if let Some(raw) = req
        .target
        .tab_id
        .as_deref()
        .or_else(|| req.args.get("tab_id").and_then(Value::as_str))
    {
        return TabId::from_str(raw).map_err(|_| {
            Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "invalid_tab_id",
                format!("malformed tab_id '{raw}'"),
            ))
        });
    }
    if let Some(index) = req.args.get("index").and_then(Value::as_u64) {
        let idx = index as usize;
        if let Some(tid) = controller
            .state()
            .window(controller.window_id())
            .and_then(|w| w.tabs.get(idx).copied())
        {
            return Ok(tid);
        }
        return Err(Box::new(ActionResponse::err(
            req,
            ActionStatus::StaleTarget,
            "tab_index_out_of_range",
            format!("no tab at index {idx}"),
        )));
    }
    if default_to_active || req.target.use_focused {
        return controller.active_tab_id().ok_or_else(|| {
            Box::new(ActionResponse::err(
                req,
                ActionStatus::StaleTarget,
                "no_active_tab",
                "no active tab in window",
            ))
        });
    }
    Err(Box::new(ActionResponse::err(
        req,
        ActionStatus::Unsupported,
        "missing_target",
        "requires target tab_id (or index)",
    )))
}

// ============================================================================
// Wire Framing & Linux `SO_PEERCRED` Helpers (exact `omasium-broker` parity)
// ============================================================================

fn write_json_line<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), BrokerError> {
    let encoded = serde_json::to_string(msg)?;
    if encoded.len() + 1 > MAX_FRAME_BYTES {
        return Err(BrokerError::FrameTooLarge {
            max: MAX_FRAME_BYTES,
        });
    }
    writer.write_all(encoded.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn read_json_line<R: BufRead, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<Option<T>, BrokerError> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok(bytes) => bytes,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                return Err(BrokerError::Timeout);
            }
            Err(e) => return Err(BrokerError::Io(e)),
        };
        if available.is_empty() {
            if total == 0 {
                return Ok(None);
            }
            return Err(BrokerError::Disconnected);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if total + pos + 1 > MAX_FRAME_BYTES {
                return Err(BrokerError::FrameTooLarge {
                    max: MAX_FRAME_BYTES,
                });
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let chunk_len = available.len();
        if total + chunk_len > MAX_FRAME_BYTES {
            return Err(BrokerError::FrameTooLarge {
                max: MAX_FRAME_BYTES,
            });
        }
        buf.extend_from_slice(available);
        total += chunk_len;
        reader.consume(chunk_len);
    }

    if buf.ends_with(b"\r") {
        buf.pop();
    }
    let decoded = serde_json::from_slice(&buf)?;
    Ok(Some(decoded))
}

#[cfg(target_os = "linux")]
fn verify_peer_same_uid(stream: &UnixStream) -> Result<i32, BrokerError> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `stream.as_raw_fd()` is a valid Unix domain socket fd and `cred` has exact size `len`.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast::<libc::c_void>(),
            &raw mut len,
        )
    };
    if rc != 0 {
        return Err(BrokerError::PeerAuthFailed(
            io::Error::last_os_error().to_string(),
        ));
    }
    // SAFETY: `geteuid` is always safe to call.
    let expected_uid = unsafe { libc::geteuid() };
    if cred.uid != expected_uid {
        return Err(BrokerError::PeerAuthFailed(format!(
            "peer UID {} does not match broker UID {expected_uid}",
            cred.uid
        )));
    }
    Ok(cred.pid)
}

#[cfg(not(target_os = "linux"))]
fn verify_peer_same_uid(_stream: &UnixStream) -> Result<i32, BrokerError> {
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::agent_tab::AgentLaunchContext;
    use crate::shell::host_protocol::HelperExtensionEvent;
    use omasium::Route;
    use omasium_broker::BrokerClient;
    use omasium_config::MediaConfig;
    use omasium_protocol::{ActionId, TargetRef};
    use omasium_store::Store;

    fn req(id: &str, action: &str) -> ActionRequest {
        ActionRequest::new(id, ActionId::new(action))
    }

    #[test]
    fn live_broker_server_client_roundtrip_drives_shell_and_enforces_security() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("omasium.sock");
        let mut server = BrokerBridgeServer::bind(&sock_path).unwrap();

        // 1. Socket permissions MUST be strictly owner-only `0600`.
        let mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "broker Unix socket must have 0600 permissions");

        // 2. AgentLaunchContext carries real socket + token on ordinary tabs, strips token on Private!
        let ordinary_ctx = AgentLaunchContext {
            socket_path: server.socket_path().to_path_buf(),
            session_token: Some(server.owner_token().as_str().to_owned()),
            tab_id: "tab_1".into(),
            workspace: "Main".into(),
            project_dir: dir.path().to_path_buf(),
            is_private: false,
        };
        let ord_env = ordinary_ctx.env_pairs();
        assert!(
            ord_env
                .iter()
                .any(|(k, v)| k == "OMASIUM_SOCKET" && v == &sock_path.display().to_string())
        );
        assert!(
            ord_env
                .iter()
                .any(|(k, v)| k == "OMASIUM_SESSION_TOKEN" && v == server.owner_token().as_str())
        );

        let private_ctx = AgentLaunchContext {
            socket_path: server.socket_path().to_path_buf(),
            session_token: Some(server.owner_token().as_str().to_owned()),
            tab_id: "tab_priv".into(),
            workspace: "Private".into(),
            project_dir: dir.path().to_path_buf(),
            is_private: true,
        };
        let priv_env = private_ctx.env_pairs();
        assert!(
            !priv_env.iter().any(|(k, _)| k == "OMASIUM_SESSION_TOKEN"),
            "Private tab MUST strictly strip OMASIUM_SESSION_TOKEN"
        );

        // 3. Invalid owner token is rejected immediately during handshake.
        let bad_token = PairingToken::from_raw("wrong-token");
        assert!(matches!(
            BrokerClient::connect_owner(&sock_path, bad_token),
            Err(BrokerError::AuthDenied(_))
        ));

        // 4. Spawn foreground dispatcher thread simulating the GPUI main loop!
        let req_rx = server.take_request_rx().unwrap();
        let cfg_dir = dir.path().to_path_buf();
        let captured_commands: Arc<Mutex<Vec<HostCommand>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_cmds_bg = Arc::clone(&captured_commands);

        let ui_thread = thread::spawn(move || {
            let store = Store::open_in_memory("phase53-broker").unwrap();
            let (mut ctrl, _) = ShellController::new_with_initial_page(
                Page::Web(Route::Web("https://docs.example.com/start".into())),
                Some(store),
            );
            let vid = ctrl.active_view_id().unwrap();
            ctrl.on_helper_extension_event(HelperExtensionEvent::DownloadStarted {
                download_id: 42,
                view_id: vid.raw(),
                url: "https://docs.example.com/pkg.tar.zst".into(),
                original_url: "https://docs.example.com/pkg.tar.zst".into(),
                suggested_name: "pkg.tar.zst".into(),
                full_path: "/tmp/pkg.tar.zst".into(),
                mime_type: "application/zstd".into(),
                total_bytes: 2048,
                is_private: false,
            });
            ctrl.on_helper_extension_event(HelperExtensionEvent::AudioStateChanged {
                view_id: vid.raw(),
                audible: true,
                muted: false,
                has_video_access: false,
                has_audio_access: false,
            });
            let mut panel = RightPanelState::default();
            let mpris = MprisController::new(MediaConfig::default());
            let cfg = OmasiumConfig::default();

            while let Ok(env) = req_rx.recv_blocking() {
                let (resp, fx) = dispatch_broker_action(
                    &env.caller,
                    &env.request,
                    &mut ctrl,
                    &mut panel,
                    Some(&mpris),
                    &cfg,
                    &cfg_dir,
                );
                if let Ok(mut guard) = captured_cmds_bg.lock() {
                    guard.extend(fx.host_commands);
                }
                let _ = env.reply_tx.send(resp);
            }
        });

        // 5. External unprivileged client can query capabilities/commands, but mutations are Denied.
        let mut ext = BrokerClient::connect_external(&sock_path, "untrusted-agent").unwrap();
        let cap_resp = ext.send(&req("req_cap", "capabilities")).unwrap();
        assert_eq!(cap_resp.status, ActionStatus::Ok);
        let denied_resp = ext.send(&req("req_deny", "tab.open")).unwrap();
        assert_eq!(denied_resp.status, ActionStatus::Denied);
        drop(ext);

        // 6. Authenticated Owner client exercises full Phase 5.3 action surface end-to-end!
        let mut owner =
            BrokerClient::connect_owner(&sock_path, server.owner_token().clone()).unwrap();

        let list1 = owner.send(&req("r1", "tabs.list")).unwrap();
        assert_eq!(list1.status, ActionStatus::Ok);
        let list1_res = list1.result.as_ref().unwrap();
        assert_eq!(list1_res["tabs"].as_array().unwrap().len(), 1);
        let first_tab_id = list1_res["tabs"][0]["tab_id"].as_str().unwrap().to_owned();

        // Open a second tab, focus back to first, then close the second!
        let open_resp = owner
            .send(&req("r2", "tab.open").with_args(json!({ "url": "omasium://draft/" })))
            .unwrap();
        assert_eq!(open_resp.status, ActionStatus::Ok);
        let second_tab_id = open_resp.result.as_ref().unwrap()["tab_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let focus_resp = owner
            .send(&req("r3", "tab.focus").with_target(TargetRef {
                tab_id: Some(first_tab_id.clone()),
                ..TargetRef::default()
            }))
            .unwrap();
        assert_eq!(focus_resp.status, ActionStatus::Ok);

        let close_resp = owner
            .send(&req("r4", "tab.close").with_target(TargetRef {
                tab_id: Some(second_tab_id),
                ..TargetRef::default()
            }))
            .unwrap();
        assert_eq!(close_resp.status, ActionStatus::Ok);

        // Panel open / close.
        let p_open = owner
            .send(&req("r5", "panel.open").with_args(json!({ "tab": "about" })))
            .unwrap();
        assert_eq!(p_open.status, ActionStatus::Ok);
        let p_open_res = p_open.result.as_ref().unwrap();
        assert_eq!(p_open_res["open"], json!(true));
        assert_eq!(p_open_res["tab"], json!("about"));

        let p_close = owner.send(&req("r6", "panel.close")).unwrap();
        assert_eq!(p_close.status, ActionStatus::Ok);
        assert_eq!(p_close.result.as_ref().unwrap()["open"], json!(false));

        // Shield set_mode -> Off sets lowered indicator & emits HostCommand::SetHostShieldMode.
        let sh_set = owner
            .send(
                &req("r7", "shield.set_mode")
                    .with_args(json!({ "host": "docs.example.com", "mode": "off" })),
            )
            .unwrap();
        assert_eq!(sh_set.status, ActionStatus::Ok);
        assert_eq!(
            sh_set.result.as_ref().unwrap()["show_lowered_indicator"],
            json!(true)
        );

        let sh_status = owner.send(&req("r8", "shield.status")).unwrap();
        assert_eq!(sh_status.status, ActionStatus::Ok);
        let sh_res = sh_status.result.as_ref().unwrap();
        assert_eq!(sh_res["mode"], json!("off"));
        assert_eq!(sh_res["show_lowered_indicator"], json!(true));

        // Downloads list & pause.
        let dl_list = owner.send(&req("r9", "downloads.list")).unwrap();
        assert_eq!(dl_list.status, ActionStatus::Ok);
        let dl_res = dl_list.result.as_ref().unwrap();
        assert_eq!(dl_res["downloads"].as_array().unwrap().len(), 1);
        assert_eq!(dl_res["downloads"][0]["filename"], json!("pkg.tar.zst"));

        let dl_pause = owner
            .send(&req("r10", "downloads.pause").with_args(json!({ "download_id": 42 })))
            .unwrap();
        assert_eq!(dl_pause.status, ActionStatus::Ok);
        assert_eq!(
            dl_pause.result.as_ref().unwrap()["filename"],
            json!("pkg.tar.zst")
        );

        // Media toggle mute emits HostCommand::SetTabMuted.
        let mute_resp = owner.send(&req("r11", "media.toggle_mute")).unwrap();
        assert_eq!(mute_resp.status, ActionStatus::Ok);
        assert_eq!(mute_resp.result.as_ref().unwrap()["muted"], json!(true));

        // Verify CEF HostCommands were produced for Shield, Downloads, and Mute!
        {
            let cmds = captured_commands.lock().unwrap();
            assert!(cmds.iter().any(|c| matches!(
                c,
                HostCommand::SetHostShieldMode { host, mode: WireShieldMode::Off }
                if host == "docs.example.com"
            )));
            assert!(
                cmds.iter()
                    .any(|c| matches!(c, HostCommand::PauseDownload { download_id: 42 }))
            );
            assert!(
                cmds.iter()
                    .any(|c| matches!(c, HostCommand::SetTabMuted { muted: true, .. }))
            );
        }

        // Clean shutdown drops client, stops server, joins UI thread, and removes socket file!
        drop(owner);
        server.shutdown();
        ui_thread.join().unwrap();
        assert!(
            !sock_path.exists(),
            "broker Unix socket file must be cleanly removed on shutdown"
        );
    }

    #[test]
    fn private_step_suspends_all_cli_mcp_agent_access_and_blocks_passkey_ipc_control() {
        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("omasium-passkey.sock");
        let mut server = BrokerBridgeServer::bind(&sock_path).unwrap();
        assert!(!server.is_private_step_suspended());

        let private_step_flag = Arc::new(AtomicBool::new(false));
        let ui_flag = Arc::clone(&private_step_flag);
        let req_rx = server.take_request_rx().unwrap();
        let cfg_dir = dir.path().to_path_buf();

        let ui_thread = thread::spawn(move || {
            let store = Store::open_in_memory("passkey-private-step").unwrap();
            let (mut ctrl, _) = ShellController::new_with_initial_page(
                Page::Web(Route::Web("https://github.com/login".into())),
                Some(store),
            );
            let mut panel = RightPanelState::default();
            let cfg = OmasiumConfig::default();

            while let Ok(env) = req_rx.recv_blocking() {
                let suspended = ui_flag.load(Ordering::SeqCst);
                let (resp, _) = dispatch_broker_action_with_private_step(
                    &env.caller,
                    &env.request,
                    &mut ctrl,
                    &mut panel,
                    None,
                    &cfg,
                    &cfg_dir,
                    suspended,
                    false,
                );
                let _ = env.reply_tx.send(resp);
            }
        });

        let mut owner =
            BrokerClient::connect_owner(&sock_path, server.owner_token().clone()).unwrap();
        let mut ext = BrokerClient::connect_external(&sock_path, "external-mcp-agent").unwrap();

        // 1. Even outside Private Step, driving Passkey Modal over IPC is strictly forbidden!
        for forbidden in [
            "passkey.preview",
            "passkey.submit_pin",
            "webauthn.resolve",
            "auth.passkey.approve",
        ] {
            let r_owner = owner.send(&req("f_o", forbidden)).unwrap();
            assert_eq!(r_owner.status, ActionStatus::Denied);
            assert_eq!(
                r_owner.error.as_ref().map(|e| e.code.as_str()),
                Some("human_only_passkey")
            );
            let r_ext = ext.send(&req("f_e", forbidden)).unwrap();
            assert_eq!(r_ext.status, ActionStatus::Denied);
            assert_eq!(
                r_ext.error.as_ref().map(|e| e.code.as_str()),
                Some("human_only_passkey")
            );
        }

        // Owner diagnostic check succeeds outside Private Step, denied for external clients.
        let diag_ok = owner.send(&req("d1", "auth.passkey_check")).unwrap();
        assert_eq!(diag_ok.status, ActionStatus::Ok);
        let diag_ext = ext.send(&req("d2", "auth.passkey_check")).unwrap();
        assert_eq!(diag_ext.status, ActionStatus::Denied);

        // 2. Activate Private Step (Passkey Modal opens!) -> BOTH owner-token Agent & external CLI are paused!
        server.set_private_step_suspended(true);
        private_step_flag.store(true, Ordering::SeqCst);
        assert!(server.is_private_step_suspended());

        let cap_owner = owner.send(&req("c1", "capabilities")).unwrap();
        assert_eq!(cap_owner.status, ActionStatus::Ok);
        assert_eq!(
            cap_owner.result.as_ref().unwrap()["session"]["private_step_suspended"],
            json!(true)
        );
        assert_eq!(
            cap_owner.result.as_ref().unwrap()["session"]["can_mutate_tabs"],
            json!(false)
        );

        let paused_owner = owner.send(&req("p1", "tabs.list")).unwrap();
        assert_eq!(paused_owner.status, ActionStatus::Denied);
        assert_eq!(
            paused_owner.error.as_ref().map(|e| e.code.as_str()),
            Some("private_step_suspended")
        );

        let paused_ext = ext.send(&req("p2", "commands")).unwrap();
        assert_eq!(paused_ext.status, ActionStatus::Denied);
        assert_eq!(
            paused_ext.error.as_ref().map(|e| e.code.as_str()),
            Some("private_step_suspended")
        );

        // 3. Lift Private Step (Passkey Modal dismissed!) -> owner access resumes cleanly.
        server.set_private_step_suspended(false);
        private_step_flag.store(false, Ordering::SeqCst);
        assert!(!server.is_private_step_suspended());

        let resumed_owner = owner.send(&req("r1", "tabs.list")).unwrap();
        assert_eq!(resumed_owner.status, ActionStatus::Ok);

        drop(owner);
        drop(ext);
        server.shutdown();
        ui_thread.join().unwrap();
    }

    #[test]
    fn second_bind_refuses_to_clobber_live_broker_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("broker.sock");
        let first = BrokerBridgeServer::bind(&sock).expect("first bind succeeds");

        // A concurrent second bind on the same socket path must fail with AddrInUse
        // without unlinking or replacing the live socket.
        let second = BrokerBridgeServer::bind(&sock);
        assert!(
            second.is_err(),
            "second bind must fail while first holds lock"
        );
        assert!(sock.exists(), "live socket must remain intact");

        first.shutdown();
        assert!(!sock.exists(), "owner shutdown cleans up socket");

        // After clean shutdown, binding succeeds again.
        let third = BrokerBridgeServer::bind(&sock).expect("bind after shutdown succeeds");
        third.shutdown();
    }

    #[test]
    fn page_origin_and_origin_wait_track_private_step_and_redact_external_tabs() {
        let store = Store::open_in_memory("origin-wait-test").unwrap();
        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web(
                "https://user:pass@auth.idp.example/oauth?code=SECRET_123&redirect_uri=https://console.example/cb#id_token=JWT".into(),
            )),
            Some(store),
        );
        let tab_id = ctrl.active_tab_id().unwrap().to_string();
        let mut panel = RightPanelState::default();
        let cfg = OmasiumConfig::default();
        let cfg_dir = std::path::PathBuf::from("/tmp");
        let ext = CallerIdentity::ExternalClient {
            session_id: "sess-ext".into(),
            client_id: "mbp-agent".into(),
        };

        // 1. External tab.list redacts query/fragment/userinfo to origin+path + origin.
        let (list_resp, _) = dispatch_broker_action_with_private_step(
            &ext,
            &req("t_list", "tab.list"),
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            true,
        );
        assert_eq!(list_resp.status, ActionStatus::Ok);
        let row = &list_resp.result.as_ref().unwrap()["tabs"][0];
        assert_eq!(row["url"], json!("https://auth.idp.example/oauth"));
        assert_eq!(row["origin"], json!("https://auth.idp.example"));
        assert!(!row.to_string().contains("SECRET_123"));
        assert!(!row.to_string().contains("redirect_uri"));

        // 2. During an active Private Step, an approved external client reads redacted status only.
        let mut origin_req = req("o_priv", "page.origin");
        origin_req.target.tab_id = Some(tab_id.clone());
        let (priv_resp, _) = dispatch_broker_action_with_private_step(
            &ext,
            &origin_req,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            true,
            true,
        );
        assert_eq!(priv_resp.status, ActionStatus::Ok);
        let priv_res = priv_resp.result.as_ref().unwrap();
        assert_eq!(priv_res["origin"], Value::Null);
        assert_eq!(priv_res["redacted"], json!(true));
        assert_eq!(priv_res["private_step_active"], json!(true));

        // Unapproved external client during Private Step stays strictly suspended.
        let (unapproved_priv, _) = dispatch_broker_action_with_private_step(
            &ext,
            &origin_req,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            true,
            false,
        );
        assert_eq!(unapproved_priv.status, ActionStatus::Denied);
        assert_eq!(
            unapproved_priv.error.as_ref().map(|e| e.code.as_str()),
            Some("private_step_suspended")
        );

        // 3. Outside Private Step, page.origin returns only scheme://host[:port].
        let (live_origin, _) = dispatch_broker_action_with_private_step(
            &ext,
            &origin_req,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            true,
        );
        assert_eq!(live_origin.status, ActionStatus::Ok);
        assert_eq!(
            live_origin.result.as_ref().unwrap()["origin"],
            json!("https://auth.idp.example")
        );

        // 4. Origin-only wait evaluates origin_not / origin cleanly without DOM access.
        let mut wait_req = req("w_orig", "page.wait");
        wait_req.target.tab_id = Some(tab_id.clone());
        wait_req.args = json!({
            "origin": "https://console.example",
            "origin_not": "https://auth.idp.example"
        });
        assert!(is_origin_only_wait_request(&wait_req));
        let (not_yet, _) = dispatch_broker_action_with_private_step(
            &ext, &wait_req, &mut ctrl, &mut panel, None, &cfg, &cfg_dir, false, true,
        );
        assert_eq!(not_yet.status, ActionStatus::Ok);
        assert_eq!(not_yet.result.as_ref().unwrap()["matched"], json!(false));
        let timeout_msg =
            format_origin_wait_timeout_message(&wait_req, not_yet.result.as_ref().unwrap());
        assert!(timeout_msg.contains("https://auth.idp.example"));
        assert!(!timeout_msg.contains("SECRET_123"));
        assert!(!timeout_msg.contains("/oauth"));
    }

    #[test]
    fn background_tab_navigation_and_history_never_steal_active_tab_focus() {
        let store = Store::open_in_memory("bg-nav-no-focus-steal").unwrap();
        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web("https://owner.example/work".into())),
            Some(store),
        );
        let owner_tab = ctrl.active_tab_id().unwrap();
        let (agent_tab, _) = ctrl
            .open_new_tab(
                Page::Web(Route::Web("https://agent.example/step1".into())),
                Some(owner_tab),
                false,
            )
            .unwrap();
        assert_eq!(ctrl.active_tab_id(), Some(owner_tab));

        let mut panel = RightPanelState::default();
        let cfg = OmasiumConfig::default();
        let cfg_dir = std::path::PathBuf::from("/tmp");
        let ext = CallerIdentity::ExternalClient {
            session_id: "sess-bg".into(),
            client_id: "bg-agent".into(),
        };

        let agent_vid = ctrl.tab(agent_tab).unwrap().view_id.expect("agent view");
        let mut nav = req("n1", "tab.navigate");
        nav.target.tab_id = Some(agent_tab.to_string());
        nav.args = json!({ "url": "https://agent.example/step2" });
        let (nav_resp, nav_fx) = dispatch_broker_action_with_private_step(
            &ext, &nav, &mut ctrl, &mut panel, None, &cfg, &cfg_dir, false, true,
        );
        assert_eq!(nav_resp.status, ActionStatus::Ok, "{nav_resp:?}");
        assert_eq!(nav_resp.result.as_ref().unwrap()["background"], json!(true));
        assert_eq!(ctrl.active_tab_id(), Some(owner_tab));
        assert!(
            nav_fx.engine_effects.iter().any(|fx| matches!(
                fx,
                crate::shell::cef_engine::EngineEffect::NavigateCefView { view_id, route }
                    if *view_id == agent_vid && route.url() == "https://agent.example/step2"
            )),
            "expected NavigateCefView for background tab: {:?}",
            nav_fx.engine_effects
        );
        assert!(
            !nav_fx.engine_effects.iter().any(|fx| matches!(
                fx,
                crate::shell::cef_engine::EngineEffect::SetFocus { view_id, focused: true }
                    if *view_id == agent_vid
            )),
            "background navigate must never emit SetFocus(true) on background tab"
        );

        for (id, action) in [
            ("n2", "tab.reload"),
            ("n3", "tab.back"),
            ("n4", "tab.forward"),
        ] {
            let mut op = req(id, action);
            op.target.tab_id = Some(agent_tab.to_string());
            let (resp, _) = dispatch_broker_action_with_private_step(
                &ext, &op, &mut ctrl, &mut panel, None, &cfg, &cfg_dir, false, true,
            );
            assert_eq!(resp.status, ActionStatus::Ok, "{action}: {resp:?}");
            assert_eq!(resp.result.as_ref().unwrap()["background"], json!(true));
            assert_eq!(
                ctrl.active_tab_id(),
                Some(owner_tab),
                "{action} must not steal owner's active tab focus"
            );
        }
    }

    #[test]
    fn external_organize_grant_enforces_separation_privacy_dry_run_own_undo_no_reload_and_restart_persistence()
     {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("omasium-org.sqlite");
        let store = Store::open(&db, "org-test").unwrap();

        let (mut ctrl, _) = ShellController::new_with_initial_page(
            Page::Web(Route::Web("https://docs.rs/omasium".into())),
            Some(store),
        );
        let t1 = ctrl.active_tab_id().unwrap();
        let (t2, _) = ctrl
            .open_new_tab(
                Page::Web(Route::Web("https://github.com/bowerbird-si/omasium".into())),
                Some(t1),
                false,
            )
            .unwrap();
        let t1_view_before = ctrl.tab(t1).unwrap().view_id.expect("live view t1");
        let main_win = ctrl.window_id();

        // Create a named workspace ("Work") with an ordinary tab, AND a Private window with a private tab.
        let (work_ws_id, _, _) = ctrl.create_and_activate_workspace("Work").unwrap();
        let work_tab = ctrl.active_tab_id().unwrap();
        let work_win = ctrl.window_id();

        let _ = ctrl.switch_or_create_private_workspace(Some(Page::Web(Route::Web(
            "https://secret.private.example/token=abc".into(),
        ))));
        let priv_win = ctrl.window_id();
        let priv_tab = ctrl.active_tab_id().unwrap();

        let _ = ctrl.switch_to_workspace_index(0);
        assert_eq!(ctrl.window_id(), main_win);

        let mut panel = RightPanelState::default();
        let cfg = OmasiumConfig::default();
        let cfg_dir = dir.path().to_path_buf();
        let mut client_batches: BTreeMap<BatchId, String> = BTreeMap::new();

        let owner = CallerIdentity::Owner {
            pairing_id: "owner-1".into(),
            label: "owner".into(),
        };
        let ext_a = CallerIdentity::ExternalClient {
            session_id: "ext-a".into(),
            client_id: "agent-a".into(),
        };
        let ext_b = CallerIdentity::ExternalClient {
            session_id: "ext-b".into(),
            client_id: "agent-b".into(),
        };
        let no_access = crate::agent_access::ExternalAccessOutcome::default();
        let browse_only = crate::agent_access::ExternalAccessOutcome {
            browse: true,
            organize: false,
            client_key: Some("key-a".into()),
        };
        let org_only_a = crate::agent_access::ExternalAccessOutcome {
            browse: false,
            organize: true,
            client_key: Some("key-a".into()),
        };
        let org_only_b = crate::agent_access::ExternalAccessOutcome {
            browse: false,
            organize: true,
            client_key: Some("key-b".into()),
        };

        // 1. Denied without approval.
        for act in [
            "organization.snapshot",
            "folder.create",
            "organization.apply",
            "tab.list",
        ] {
            let (resp, _) = dispatch_broker_action_with_access(
                &ext_a,
                &req("unapproved", act),
                &mut ctrl,
                &mut panel,
                None,
                &cfg,
                &cfg_dir,
                false,
                &no_access,
                &mut client_batches,
            );
            assert_eq!(resp.status, ActionStatus::Denied, "unapproved {act}");
        }

        // 2. Browsing-only grant is DENIED all organize actions and cross-workspace tab.list.
        for act in [
            "organization.snapshot",
            "folder.create",
            "folder.rename",
            "folder.move",
            "folder.reorder",
            "folder.toggle",
            "organization.apply",
            "organization.undo",
        ] {
            let (resp, _) = dispatch_broker_action_with_access(
                &ext_a,
                &req("browse-denied", act),
                &mut ctrl,
                &mut panel,
                None,
                &cfg,
                &cfg_dir,
                false,
                &browse_only,
                &mut client_batches,
            );
            assert_eq!(
                resp.status,
                ActionStatus::Denied,
                "browse-only must be denied {act}"
            );
        }
        let mut browse_other_win = req("browse-w", "tab.list");
        browse_other_win.target.window_id = Some(work_win.to_string());
        let (browse_w_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &browse_other_win,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &browse_only,
            &mut client_batches,
        );
        assert_eq!(browse_w_resp.status, ActionStatus::Denied);

        // 3. Organize-only grant is DENIED wider page/tab actions and `folder.delete`.
        for act in [
            "page.snapshot",
            "page.click",
            "tab.open",
            "tab.close",
            "folder.delete",
            "note.read",
            "auth.passkey_check",
        ] {
            let (resp, _) = dispatch_broker_action_with_access(
                &ext_a,
                &req("org-denied", act),
                &mut ctrl,
                &mut panel,
                None,
                &cfg,
                &cfg_dir,
                false,
                &org_only_a,
                &mut client_batches,
            );
            assert_eq!(
                resp.status,
                ActionStatus::Denied,
                "organize-only must be denied {act}"
            );
        }

        // Capabilities reflect exact separated scope.
        let (cap_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &req("cap", "capabilities"),
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(cap_resp.status, ActionStatus::Ok);
        let sess_cap = &cap_resp.result.as_ref().unwrap()["session"];
        assert_eq!(sess_cap["can_mutate_organization"], json!(true));
        assert_eq!(sess_cap["can_mutate_tabs"], json!(false));
        assert_eq!(sess_cap["can_access_private_windows"], json!(false));

        // 4. Metadata inspection (`organization.snapshot` & `tab.list`) includes workspaces & folders
        //    and STRICTLY excludes Private windows/tabs.
        let (snap_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &req("snap", "organization.snapshot"),
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(snap_resp.status, ActionStatus::Ok, "{snap_resp:?}");
        let snap_str = serde_json::to_string(snap_resp.result.as_ref().unwrap()).unwrap();
        assert!(!snap_str.contains(&priv_win.to_string()));
        assert!(!snap_str.contains(&priv_tab.to_string()));
        assert!(!snap_str.contains("secret.private.example"));
        assert!(snap_str.contains(&work_ws_id.to_string()));
        assert!(snap_str.contains(&work_tab.to_string()));

        let mut priv_snap = req("priv-snap", "organization.snapshot");
        priv_snap.args = json!({ "workspace": "Private" });
        let (priv_snap_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &priv_snap,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(priv_snap_resp.status, ActionStatus::Denied);

        let (tl_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &req("tl", "tab.list"),
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(tl_resp.status, ActionStatus::Ok);
        let listed = tl_resp.result.as_ref().unwrap()["tabs"].as_array().unwrap();
        assert!(
            listed
                .iter()
                .all(|row| row["tab_id"] != json!(priv_tab.to_string()))
        );
        let t1_row = listed
            .iter()
            .find(|r| r["tab_id"] == json!(t1.to_string()))
            .expect("t1 in tab.list");
        assert_eq!(t1_row["workspace_id"], Value::Null);
        assert_eq!(t1_row["workspace_name"], json!("Main"));
        assert_eq!(t1_row["folder_id"], Value::Null);
        let work_row = listed
            .iter()
            .find(|r| r["tab_id"] == json!(work_tab.to_string()))
            .expect("work tab in tab.list");
        assert_eq!(work_row["workspace_id"], json!(work_ws_id.to_string()));
        assert_eq!(work_row["workspace_name"], json!("Work"));

        // 5. Non-apply `--dry-run` fails clearly without mutating state.
        let mut dry_create = req("dry-fc", "folder.create").with_dry_run(true);
        dry_create.args = json!({ "title": "ShouldNotExist" });
        let (dry_fc_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &dry_create,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(dry_fc_resp.status, ActionStatus::Unsupported);
        assert!(
            ctrl.state()
                .top_level_folders(OrgScope::Window(main_win))
                .is_empty()
        );

        // 6. Direct folder CRUD (`create`, `rename`, `move`, `reorder`, `toggle`).
        let mut fc1 = req("fc1", "folder.create");
        fc1.args = json!({ "title": "Alpha" });
        let (fc1_resp, fc1_fx) = dispatch_broker_action_with_access(
            &ext_a,
            &fc1,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(fc1_resp.status, ActionStatus::Ok, "{fc1_resp:?}");
        assert!(fc1_fx.save_session);
        let alpha_id = fc1_resp.result.as_ref().unwrap()["folder_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let mut fc2 = req("fc2", "folder.create");
        fc2.args = json!({ "title": "Beta" });
        let (fc2_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &fc2,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(fc2_resp.status, ActionStatus::Ok);
        let beta_id = fc2_resp.result.as_ref().unwrap()["folder_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let mut reord = req("fr", "folder.reorder");
        reord.target.folder_id = Some(beta_id.clone());
        reord.args = json!({ "index": 0 });
        let (reord_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &reord,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(reord_resp.status, ActionStatus::Ok);
        assert_eq!(reord_resp.result.as_ref().unwrap()["index"], json!(0));

        let mut ren = req("fren", "folder.rename");
        ren.target.folder_id = Some(beta_id.clone());
        ren.args = json!({ "title": "Beta Renamed" });
        let (ren_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &ren,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(ren_resp.status, ActionStatus::Ok);
        assert_eq!(
            ren_resp.result.as_ref().unwrap()["title"],
            json!("Beta Renamed")
        );

        let mut tog = req("ftog", "folder.toggle");
        tog.target.folder_id = Some(beta_id.clone());
        tog.args = json!({ "collapsed": true });
        let (tog_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &tog,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(tog_resp.status, ActionStatus::Ok);
        assert_eq!(tog_resp.result.as_ref().unwrap()["collapsed"], json!(true));

        let mut mv_sub = req("fmv", "folder.move");
        mv_sub.target.folder_id = Some(alpha_id.clone());
        mv_sub.args = json!({ "parent_folder_id": beta_id });
        let (mv_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &mv_sub,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(mv_resp.status, ActionStatus::Ok);
        assert_eq!(mv_resp.result.as_ref().unwrap()["depth"], json!(2));

        // 7. `organization.apply` dry-run + live apply + non-reload + own-batch-only `organization.undo`.
        let apply_args = json!({
            "label": "Group Rust docs",
            "ops": [
                { "action": "folder.create", "title": "Docs", "ref": "docs" },
                { "action": "tab.move", "tab_id": t1.to_string(), "folder_id": "docs" },
                { "action": "tab.reorder", "tab_id": t2.to_string(), "index": 0 }
            ]
        });
        let mut dry_apply = req("dry-apply", "organization.apply").with_dry_run(true);
        dry_apply.args = apply_args.clone();
        let (dry_apply_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &dry_apply,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(
            dry_apply_resp.status,
            ActionStatus::Ok,
            "{dry_apply_resp:?}"
        );
        assert_eq!(
            dry_apply_resp.result.as_ref().unwrap()["dry_run"],
            json!(true)
        );
        assert_eq!(
            dry_apply_resp.result.as_ref().unwrap()["batch_id"],
            Value::Null
        );
        assert_eq!(ctrl.state().effective_tab_folder(t1), None);

        let mut live_apply = req("live-apply", "organization.apply");
        live_apply.args = apply_args;
        let (live_apply_resp, live_apply_fx) = dispatch_broker_action_with_access(
            &ext_a,
            &live_apply,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(
            live_apply_resp.status,
            ActionStatus::Ok,
            "{live_apply_resp:?}"
        );
        assert!(live_apply_fx.save_session);
        let batch_a = live_apply_resp.result.as_ref().unwrap()["batch_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let docs_fid = live_apply_resp.result.as_ref().unwrap()["folder_refs"]["docs"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            ctrl.state().effective_tab_folder(t1).map(|f| f.to_string()),
            Some(docs_fid.clone())
        );
        // Moving tab into folder MUST NOT reload it or replace its ViewId.
        assert_eq!(ctrl.tab(t1).unwrap().view_id, Some(t1_view_before));

        // External client CANNOT smuggle `folder.delete` or Private tab in `organization.apply`.
        let mut smuggle_del = req("smuggle-del", "organization.apply");
        smuggle_del.args = json!({
            "ops": [{ "action": "folder.delete", "folder_id": docs_fid }]
        });
        let (smuggle_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &smuggle_del,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(smuggle_resp.status, ActionStatus::Denied);

        let mut smuggle_priv = req("smuggle-priv", "organization.apply");
        smuggle_priv.args = json!({
            "ops": [{ "action": "tab.move", "tab_id": priv_tab.to_string(), "folder_id": docs_fid }]
        });
        let (smuggle_priv_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &smuggle_priv,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(smuggle_priv_resp.status, ActionStatus::Denied);

        // Create a batch as owner and a batch as client B -> client A CANNOT undo either!
        let mut owner_apply = req("own-apply", "organization.apply");
        owner_apply.args = json!({
            "ops": [{ "action": "folder.create", "title": "OwnerFolder" }]
        });
        let (owner_apply_resp, _) = dispatch_broker_action_with_access(
            &owner,
            &owner_apply,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &no_access,
            &mut client_batches,
        );
        let owner_batch = owner_apply_resp.result.as_ref().unwrap()["batch_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let mut b_apply = req("b-apply", "organization.apply");
        b_apply.args = json!({
            "ops": [{ "action": "folder.create", "title": "ClientBFolder" }]
        });
        let (b_apply_resp, _) = dispatch_broker_action_with_access(
            &ext_b,
            &b_apply,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_b,
            &mut client_batches,
        );
        let batch_b = b_apply_resp.result.as_ref().unwrap()["batch_id"]
            .as_str()
            .unwrap()
            .to_owned();

        for foreign in [&owner_batch, &batch_b] {
            let mut undo_foreign = req("undo-foreign", "organization.undo");
            undo_foreign.target.batch_id = Some(foreign.clone());
            let (resp, _) = dispatch_broker_action_with_access(
                &ext_a,
                &undo_foreign,
                &mut ctrl,
                &mut panel,
                None,
                &cfg,
                &cfg_dir,
                false,
                &org_only_a,
                &mut client_batches,
            );
            assert_eq!(resp.status, ActionStatus::Denied);
            assert_eq!(
                resp.error.as_ref().map(|e| e.code.as_str()),
                Some("batch_not_owned")
            );
        }

        // Client A undoes its own batch cleanly (even without explicit batch_id, picks its own latest).
        let (undo_a_resp, undo_a_fx) = dispatch_broker_action_with_access(
            &ext_a,
            &req("undo-a", "organization.undo"),
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(undo_a_resp.status, ActionStatus::Ok, "{undo_a_resp:?}");
        assert!(undo_a_fx.save_session);
        assert_eq!(
            undo_a_resp.result.as_ref().unwrap()["undone_batch_id"],
            json!(batch_a)
        );
        assert_eq!(ctrl.state().effective_tab_folder(t1), None);
        assert_eq!(ctrl.tab(t1).unwrap().view_id, Some(t1_view_before));

        // Calling undo again as client A fails (`nothing_to_undo`), never touching owner or client B's batches.
        let (undo_again, _) = dispatch_broker_action_with_access(
            &ext_a,
            &req("undo-a2", "organization.undo"),
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(undo_again.status, ActionStatus::Denied);
        assert_eq!(
            undo_again.error.as_ref().map(|e| e.code.as_str()),
            Some("nothing_to_undo")
        );

        // 8. Persistence across browser restart: create folder + group t1, save, drop, reopen DB.
        let mut persist_apply = req("persist-apply", "organization.apply");
        persist_apply.args = json!({
            "label": "Persist folders",
            "ops": [
                { "action": "folder.create", "title": "Persisted Group", "ref": "pg" },
                { "action": "tab.move", "tab_id": t1.to_string(), "folder_id": "pg" }
            ]
        });
        let (persist_resp, _) = dispatch_broker_action_with_access(
            &ext_a,
            &persist_apply,
            &mut ctrl,
            &mut panel,
            None,
            &cfg,
            &cfg_dir,
            false,
            &org_only_a,
            &mut client_batches,
        );
        assert_eq!(persist_resp.status, ActionStatus::Ok);
        ctrl.save_session_snapshot();
        drop(ctrl);

        let store2 = Store::open(&db, "org-test").unwrap();
        let (restored, _) =
            ShellController::new_restoring_or_default(Page::Start, Some(store2), true);
        let restored_scope = OrgScope::Window(restored.window_id());
        let restored_top = restored.state().top_level_folders(restored_scope);
        let restored_group = restored_top
            .iter()
            .find(|f| f.title == "Persisted Group")
            .expect("created folder must survive browser restart");
        let restored_tab = restored
            .state()
            .windows()
            .into_iter()
            .flat_map(|w| w.tabs.iter())
            .filter_map(|&tid| restored.tab(tid))
            .find(|t| t.current_url.contains("docs.rs/omasium"))
            .expect("tab t1 must survive restart");
        assert_eq!(
            restored.state().effective_tab_folder(restored_tab.id),
            Some(restored_group.id),
            "tab folder membership must survive browser restart"
        );
        // Depth-2 folder structure (`Beta Renamed` -> `Alpha`) and collapsed state also survived restart.
        let restored_beta = restored_top
            .iter()
            .find(|f| f.title == "Beta Renamed")
            .expect("renamed parent folder must survive restart");
        assert!(restored_beta.collapsed);
        assert_eq!(restored_beta.child_folders.len(), 1);
        let restored_alpha = restored
            .folder(restored_beta.child_folders[0])
            .expect("depth-2 child folder must survive restart");
        assert_eq!(restored_alpha.title, "Alpha");
        assert_eq!(restored_alpha.parent_folder_id, Some(restored_beta.id));
    }
}
