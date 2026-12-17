//! Optional Gated Dev-Profile CDP Bridge Specification & Guard (`docs/cli.md`).
//!
//! Enforces Omasium's hard security invariants for `omasium dev cdp-session`:
//! 1. Strictly refuses `Main`, ordinary persistent human profiles, and `Private`
//!    windows (`DevCdpError::DisposableDevProfileRequired`).
//! 2. Requires an explicit development automation grant (never silently enabled).
//! 3. Binds strictly to an owner-only `0600` Unix socket, a stdio pipe, or a
//!    `127.0.0.1`/`::1` ephemeral loopback port guarded by a constant-time
//!    cryptographically random bearer token (NEVER `0.0.0.0` or unauthenticated TCP).
//! 4. Revocation immediately invalidates the bearer token, signals the session's
//!    [`CancelToken`], and tears down the dev session.

use crate::error::{CancelReason, CancelToken, DevCdpError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

/// Required owner-only file permission mode for a dev CDP Unix domain socket.
pub const REQUIRED_UNIX_SOCKET_MODE: u32 = 0o600;

/// Profile security classification evaluated by [`DevCdpGuard`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DevProfileKind {
    /// The signed-in default human `Main` profile (ALWAYS REFUSED).
    Main,
    /// An ordinary persistent human profile such as `Studio` (ALWAYS REFUSED).
    PersistentHuman { name: String },
    /// An ephemeral `Private` window profile (ALWAYS REFUSED).
    Private,
    /// An explicitly created, isolated, disposable development profile (ONLY eligible kind).
    DisposableDev {
        profile_id: String,
        name: String,
        temp_root: PathBuf,
    },
}

impl DevProfileKind {
    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            Self::Main => "Main",
            Self::PersistentHuman { name } => name.as_str(),
            Self::Private => "Private",
            Self::DisposableDev { name, .. } => name.as_str(),
        }
    }
}

/// Bind transport specification for a gated dev-profile CDP session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum CdpBindTransport {
    /// Owner-only Unix domain socket (MUST use mode `0o600`).
    UnixSocket { path: PathBuf, file_mode: u32 },
    /// Local parent-child stdio pipe (`--remote-debugging-pipe`).
    StdioPipe,
    /// Loopback TCP ephemeral port (`127.0.0.1:<port>` or `[::1]:<port>`), strictly
    /// paired with a constant-time bearer token.
    LoopbackTcp {
        addr: SocketAddr,
        require_bearer_token: bool,
    },
}

/// Cryptographically random 256-bit bearer secret for a gated dev CDP session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DevCdpBearerToken(String);

impl DevCdpBearerToken {
    /// Generate a fresh 256-bit bearer token (`omcdp_<64 hex>`).
    pub fn generate() -> Result<Self, DevCdpError> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| DevCdpError::Rng(e.to_string()))?;
        Ok(Self(format!("omcdp_{}", hex::encode(bytes))))
    }

    /// Raw token value for authenticated local handoff (never log!).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Constant-time comparison against an incoming credential string.
    #[must_use]
    pub fn matches(&self, presented: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), presented.as_bytes())
    }
}

impl fmt::Debug for DevCdpBearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DevCdpBearerToken([REDACTED])")
    }
}

/// Constant-time byte slice equality preventing bearer token timing side channels.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Validated launch & connection specification for a disposable dev-profile CDP bridge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevCdpSessionSpec {
    pub session_id: String,
    pub profile_id: String,
    pub profile_name: String,
    pub temp_root: PathBuf,
    pub transport: CdpBindTransport,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    /// Exact CEF/Chromium flags for the isolated disposable dev worker (never applied to Main).
    pub worker_launch_args: Vec<String>,
    /// Connection hint for Playwright (`chromium.connectOverCDP(...)`) excluding raw secret.
    pub endpoint_hint: String,
}

/// Lifecycle state of an active or torn-down dev CDP session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DevCdpSessionState {
    Active,
    Revoked,
    Expired,
}

#[derive(Clone, Debug)]
struct DevCdpSessionRecord {
    spec: DevCdpSessionSpec,
    token: DevCdpBearerToken,
    state: DevCdpSessionState,
    cancel: CancelToken,
    torn_down: bool,
}

/// Handle returned when [`DevCdpGuard::open_session`] succeeds.
#[derive(Clone, Debug)]
pub struct DevCdpSessionHandle {
    pub spec: DevCdpSessionSpec,
    pub bearer_token: DevCdpBearerToken,
    pub cancel: CancelToken,
}

/// Authority & transport guard controlling all optional dev-profile CDP sessions.
#[derive(Debug, Default)]
pub struct DevCdpGuard {
    next_seq: u64,
    sessions: BTreeMap<String, DevCdpSessionRecord>,
}

impl DevCdpGuard {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate policy and transport invariants, then open a disposable dev-profile CDP session.
    pub fn open_session(
        &mut self,
        profile: DevProfileKind,
        transport: CdpBindTransport,
        explicit_dev_grant: bool,
        now_ms: u64,
        ttl_ms: u64,
    ) -> Result<DevCdpSessionHandle, DevCdpError> {
        if !explicit_dev_grant {
            return Err(DevCdpError::ExplicitDevGrantRequired);
        }

        // 1. Enforce disposable dev profile ONLY (never Main, persistent human, or Private).
        let (profile_id, profile_name, temp_root) = match profile {
            DevProfileKind::Main => {
                return Err(DevCdpError::DisposableDevProfileRequired {
                    profile_name: "Main".to_owned(),
                    reason: "signed-in Main human profile is strictly forbidden from CDP exposure"
                        .to_owned(),
                });
            }
            DevProfileKind::PersistentHuman { name } => {
                return Err(DevCdpError::DisposableDevProfileRequired {
                    profile_name: name,
                    reason: "persistent human profiles are strictly forbidden from CDP exposure"
                        .to_owned(),
                });
            }
            DevProfileKind::Private => {
                return Err(DevCdpError::DisposableDevProfileRequired {
                    profile_name: "Private".to_owned(),
                    reason: "Private windows are strictly forbidden from CDP exposure".to_owned(),
                });
            }
            DevProfileKind::DisposableDev {
                profile_id,
                name,
                temp_root,
            } => {
                let clean = name.trim();
                if clean.is_empty()
                    || clean.eq_ignore_ascii_case("main")
                    || clean.eq_ignore_ascii_case("private")
                {
                    return Err(DevCdpError::DisposableDevProfileRequired {
                        profile_name: name,
                        reason: "disposable dev profile name cannot be empty, 'Main', or 'Private'"
                            .to_owned(),
                    });
                }
                if temp_root.as_os_str().is_empty() {
                    return Err(DevCdpError::DisposableDevProfileRequired {
                        profile_name: name,
                        reason: "disposable dev profile requires an isolated temporary cache root"
                            .to_owned(),
                    });
                }
                (profile_id, clean.to_owned(), temp_root)
            }
        };

        // 2. Enforce transport security (0600 Unix socket, stdio pipe, or loopback TCP + bearer token).
        let (worker_launch_args, endpoint_hint) = validate_transport(&transport, &temp_root)?;

        // 3. Mint constant-time bearer token and register live session.
        let token = DevCdpBearerToken::generate()?;
        self.next_seq += 1;
        let session_id = format!("devcdp_{:06}", self.next_seq);
        let cancel = CancelToken::new();

        let spec = DevCdpSessionSpec {
            session_id: session_id.clone(),
            profile_id,
            profile_name,
            temp_root,
            transport,
            created_at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
            worker_launch_args,
            endpoint_hint,
        };

        self.sessions.insert(
            session_id,
            DevCdpSessionRecord {
                spec: spec.clone(),
                token: token.clone(),
                state: DevCdpSessionState::Active,
                cancel: cancel.clone(),
                torn_down: false,
            },
        );

        Ok(DevCdpSessionHandle {
            spec,
            bearer_token: token,
            cancel,
        })
    }

    /// Authenticate an incoming CDP request using constant-time bearer token verification
    /// and liveness/expiration checks.
    pub fn authenticate(
        &mut self,
        session_id: &str,
        presented_token: &str,
        now_ms: u64,
    ) -> Result<&DevCdpSessionSpec, DevCdpError> {
        let Some(rec) = self.sessions.get_mut(session_id) else {
            return Err(DevCdpError::SessionRevoked {
                session_id: session_id.to_owned(),
            });
        };

        if rec.state != DevCdpSessionState::Active || rec.torn_down || rec.cancel.is_cancelled() {
            return Err(DevCdpError::SessionRevoked {
                session_id: session_id.to_owned(),
            });
        }

        if now_ms > rec.spec.expires_at_ms {
            rec.state = DevCdpSessionState::Expired;
            rec.torn_down = true;
            rec.cancel.cancel(CancelReason::DeadlineExceeded);
            return Err(DevCdpError::SessionRevoked {
                session_id: session_id.to_owned(),
            });
        }

        if !rec.token.matches(presented_token) {
            return Err(DevCdpError::InvalidToken);
        }

        Ok(&rec.spec)
    }

    /// Immediately revoke a dev CDP session, invalidating its token, cancelling any
    /// in-flight operations, and marking the dev session torn down.
    pub fn revoke(&mut self, session_id: &str) -> bool {
        let Some(rec) = self.sessions.get_mut(session_id) else {
            return false;
        };
        rec.state = DevCdpSessionState::Revoked;
        rec.torn_down = true;
        // Overwrite secret bytes in memory with a revoked sentinel so old token can never match.
        rec.token = DevCdpBearerToken(String::new());
        rec.cancel.trigger_revocation();
        true
    }

    /// Revoke all active dev CDP sessions immediately.
    pub fn revoke_all(&mut self) -> usize {
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        let mut count = 0;
        for id in ids {
            if self.revoke(&id) {
                count += 1;
            }
        }
        count
    }

    /// Inspect current session state and teardown flag.
    #[must_use]
    pub fn session_state(&self, session_id: &str) -> Option<(DevCdpSessionState, bool)> {
        self.sessions
            .get(session_id)
            .map(|rec| (rec.state, rec.torn_down))
    }

    /// Count currently active (unrevoked, non-torn-down) dev CDP sessions.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.sessions
            .values()
            .filter(|rec| rec.state == DevCdpSessionState::Active && !rec.torn_down)
            .count()
    }
}

fn validate_transport(
    transport: &CdpBindTransport,
    temp_root: &std::path::Path,
) -> Result<(Vec<String>, String), DevCdpError> {
    let mut args = vec![
        format!("--user-data-dir={}", temp_root.display()),
        "--disable-extensions".to_owned(),
        "--no-first-run".to_owned(),
    ];

    match transport {
        CdpBindTransport::UnixSocket { path, file_mode } => {
            if *file_mode != REQUIRED_UNIX_SOCKET_MODE {
                return Err(DevCdpError::InsecureSocketPermissions { mode: *file_mode });
            }
            if path.as_os_str().is_empty() {
                return Err(DevCdpError::InsecureBindAddress {
                    addr: String::new(),
                    reason: "Unix socket path cannot be empty".to_owned(),
                });
            }
            args.push("--remote-debugging-pipe".to_owned());
            let hint = format!(
                "unix://{} (mode=0600, bearer-authenticated)",
                path.display()
            );
            Ok((args, hint))
        }
        CdpBindTransport::StdioPipe => {
            args.push("--remote-debugging-pipe".to_owned());
            Ok((args, "stdio://remote-debugging-pipe".to_owned()))
        }
        CdpBindTransport::LoopbackTcp {
            addr,
            require_bearer_token,
        } => {
            if !addr.ip().is_loopback() {
                return Err(DevCdpError::InsecureBindAddress {
                    addr: addr.to_string(),
                    reason: "dev CDP TCP bridge must bind strictly to loopback (127.0.0.1 or ::1), never 0.0.0.0 or a public interface".to_owned(),
                });
            }
            if !*require_bearer_token {
                return Err(DevCdpError::UnauthenticatedTcpForbidden);
            }
            args.push(format!("--remote-debugging-address={}", addr.ip()));
            args.push(format!("--remote-debugging-port={}", addr.port()));
            let hint = format!("http://{addr} (bearer-authenticated)");
            Ok((args, hint))
        }
    }
}
