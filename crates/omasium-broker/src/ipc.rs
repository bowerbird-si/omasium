//! Local Unix domain socket IPC server ([`BrokerServer`]) and client
//! ([`BrokerClient`]) framing versioned JSON messages over a private `0600`
//! per-user socket path with Linux `SO_PEERCRED` UID verification.

use crate::auth::{CallerSummary, ClientHandshake, GrantToken, LoanToken, PairingToken};
use crate::dispatch::BrokerHost;
use crate::error::BrokerError;
use crate::wire::{WireClientMessage, WireServerMessage};
use omasium_engine::Engine;
use omasium_protocol::{ActionRequest, ActionResponse, ActionStatus, PROTOCOL_VERSION};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Maximum JSON wire frame size (4 MiB) to bound memory per connection.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Resolve the default private per-user Unix socket path (`$XDG_RUNTIME_DIR/omasium/broker.sock`).
#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR")
        && !runtime_dir.trim().is_empty()
    {
        return PathBuf::from(runtime_dir)
            .join("omasium")
            .join("broker.sock");
    }
    // SAFETY: `geteuid` is always safe to call on Unix/Linux.
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/omasium-{uid}/broker.sock"))
}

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
fn verify_peer_same_uid(stream: &UnixStream) -> Result<(), BrokerError> {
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
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn verify_peer_same_uid(_stream: &UnixStream) -> Result<(), BrokerError> {
    Ok(())
}

/// Local Unix domain socket IPC server fronting a shared [`BrokerHost`].
pub struct BrokerServer<E: Engine + Send + 'static> {
    socket_path: PathBuf,
    host: Arc<Mutex<BrokerHost<E>>>,
    shutdown: Arc<AtomicBool>,
    active_streams: Arc<Mutex<Vec<UnixStream>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl<E: Engine + Send + 'static> BrokerServer<E> {
    /// Bind a private per-user Unix socket at `socket_path` (`0600` permissions)
    /// and start accepting authenticated IPC connections.
    pub fn bind(
        socket_path: impl AsRef<Path>,
        host: Arc<Mutex<BrokerHost<E>>>,
    ) -> Result<Self, BrokerError> {
        let socket_path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = socket_path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        if let Ok(meta) = fs::symlink_metadata(&socket_path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(&socket_path);
        }

        let listener = UnixListener::bind(&socket_path)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let active_streams: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));
        let accept_shutdown = Arc::clone(&shutdown);
        let accept_host = Arc::clone(&host);
        let accept_streams = Arc::clone(&active_streams);

        let accept_thread = thread::Builder::new()
            .name("omasium-broker-accept".into())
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
                    let conn_host = Arc::clone(&accept_host);
                    let conn_shutdown = Arc::clone(&accept_shutdown);
                    let conn_streams = Arc::clone(&accept_streams);
                    if let Ok(handle) = thread::Builder::new()
                        .name("omasium-broker-conn".into())
                        .spawn(move || {
                            handle_connection(stream, conn_host, conn_shutdown);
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
            host,
            shutdown,
            active_streams,
            accept_thread: Some(accept_thread),
        })
    }

    /// Return the bound Unix domain socket path.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Access the shared [`BrokerHost`] lock for inspecting state, issuing tokens,
    /// or resolving pending human decisions from trusted chrome.
    #[must_use]
    pub fn host(&self) -> &Arc<Mutex<BrokerHost<E>>> {
        &self.host
    }

    /// Gracefully shut down the accept loop, close active client connections,
    /// join worker threads, and remove the Unix socket file.
    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        // Unblock any active server-side readers immediately.
        if let Ok(mut list) = self.active_streams.lock() {
            for s in list.drain(..) {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
        // Wake blocking `UnixListener::incoming()` cleanly without polling or sleeps.
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl<E: Engine + Send + 'static> Drop for BrokerServer<E> {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn handle_connection<E: Engine + Send + 'static>(
    stream: UnixStream,
    host: Arc<Mutex<BrokerHost<E>>>,
    shutdown: Arc<AtomicBool>,
) {
    if verify_peer_same_uid(&stream).is_err() {
        return;
    }
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    // 1. Expect Authenticate handshake as the very first frame.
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
            let auth_res = {
                let Ok(mut guard) = host.lock() else {
                    return;
                };
                guard.authenticate(&handshake)
            };
            match auth_res {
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
                Err(err) => {
                    let status = err.to_action_status();
                    let _ = write_json_line(
                        &mut writer,
                        &WireServerMessage::AuthRejected {
                            protocol_version: PROTOCOL_VERSION,
                            status,
                            exit_code: status.exit_code(),
                            reason: err.to_string(),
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

    // 2. Process framed ActionRequests under the verified CallerIdentity.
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
                let resp = {
                    let Ok(mut guard) = host.lock() else {
                        break;
                    };
                    guard.dispatch(&caller, &req)
                };
                if write_json_line(&mut writer, &WireServerMessage::Response(Box::new(resp)))
                    .is_err()
                {
                    break;
                }
            }
            WireClientMessage::Cancel { .. } => {
                // Synchronous Phase 4 operations complete immediately; accept Cancel cleanly.
            }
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

/// Authenticated client speaking the versioned JSON protocol over a Unix socket.
pub struct BrokerClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    caller: CallerSummary,
}

impl BrokerClient {
    /// Connect to `socket_path` and authenticate with an explicit [`ClientHandshake`].
    pub fn connect(
        socket_path: impl AsRef<Path>,
        handshake: ClientHandshake,
    ) -> Result<Self, BrokerError> {
        let stream = UnixStream::connect(socket_path)?;
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);

        write_json_line(
            &mut writer,
            &WireClientMessage::Authenticate {
                protocol_version: PROTOCOL_VERSION,
                handshake,
            },
        )?;

        match read_json_line::<_, WireServerMessage>(&mut reader)? {
            Some(WireServerMessage::Authenticated {
                protocol_version,
                caller,
            }) => {
                if protocol_version != PROTOCOL_VERSION {
                    return Err(BrokerError::ProtocolVersionMismatch {
                        expected: PROTOCOL_VERSION,
                        actual: protocol_version,
                    });
                }
                Ok(Self {
                    reader,
                    writer,
                    caller,
                })
            }
            Some(WireServerMessage::AuthRejected { reason, .. }) => {
                Err(BrokerError::AuthDenied(reason))
            }
            Some(other) => Err(BrokerError::UnexpectedMessage(format!("{other:?}"))),
            None => Err(BrokerError::Disconnected),
        }
    }

    /// Convenience constructor connecting as an explicitly paired Owner controller.
    pub fn connect_owner(
        socket_path: impl AsRef<Path>,
        token: PairingToken,
    ) -> Result<Self, BrokerError> {
        Self::connect(socket_path, ClientHandshake::Owner { token })
    }

    /// Convenience constructor connecting as an unprivileged ExternalClient.
    pub fn connect_external(
        socket_path: impl AsRef<Path>,
        client_id: impl Into<String>,
    ) -> Result<Self, BrokerError> {
        Self::connect(
            socket_path,
            ClientHandshake::External {
                client_id: client_id.into(),
            },
        )
    }

    /// Convenience constructor connecting with an explicit scoped OrganizeGrant token.
    pub fn connect_organize_grant(
        socket_path: impl AsRef<Path>,
        token: GrantToken,
    ) -> Result<Self, BrokerError> {
        Self::connect(socket_path, ClientHandshake::OrganizeGrant { token })
    }

    /// Convenience constructor connecting with an explicit narrow Loan token.
    pub fn connect_loan(
        socket_path: impl AsRef<Path>,
        token: LoanToken,
    ) -> Result<Self, BrokerError> {
        Self::connect(socket_path, ClientHandshake::Loan { token })
    }

    /// Return the authenticated caller identity summary reported by the broker.
    #[must_use]
    pub fn caller(&self) -> &CallerSummary {
        &self.caller
    }

    /// Configure a per-request read timeout on the underlying Unix stream.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), BrokerError> {
        self.reader.get_ref().set_read_timeout(timeout)?;
        Ok(())
    }

    /// Send a versioned [`ActionRequest`] and wait for its matching [`ActionResponse`].
    pub fn send(&mut self, request: &ActionRequest) -> Result<ActionResponse, BrokerError> {
        if let Some(ms) = request.timeout_ms {
            self.set_read_timeout(Some(Duration::from_millis(ms)))?;
        }
        write_json_line(
            &mut self.writer,
            &WireClientMessage::Request(Box::new(request.clone())),
        )?;
        match read_json_line::<_, WireServerMessage>(&mut self.reader)? {
            Some(WireServerMessage::Response(resp)) => Ok(*resp),
            Some(WireServerMessage::AuthRejected { reason, .. }) => {
                Err(BrokerError::AuthDenied(reason))
            }
            Some(other) => Err(BrokerError::UnexpectedMessage(format!("{other:?}"))),
            None => Err(BrokerError::Disconnected),
        }
    }
}
