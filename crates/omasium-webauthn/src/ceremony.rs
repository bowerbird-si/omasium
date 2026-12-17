//! Interactive Omarchy-themed GPUI Passkey Modal state machine, human-only
//! security enforcement, and automatic Private Step boundary metadata
//! (`BWB-1691`, `docs/auth-extensions.md` §4.2–§4.3).
//!
//! Security invariants:
//! - Rejects ALL non-human callers (`ExternalClient`, `OrganizeGrant`, `Loan`)
//!   with [`WebAuthnError::HumanOnlyRequired`].
//! - Engages [`CeremonyBoundary`] with `suspend_external_sessions = true` and
//!   `is_human_only = true` for the entire lifetime of the ceremony (and keeps
//!   external sessions suspended until the human explicitly decides to resume).
//! - Redacts PINs, QR secrets, raw `FIDO:/...` URIs, and P-256 private keys in
//!   every `Debug` implementation.

use crate::bridge::BridgeReplyMessage;
use crate::cable::{CableOperationHint, CableQrSession};
use crate::diagnostics::{LinuxPasskeyEnvironment, check_linux_passkey_environment};
use crate::error::WebAuthnError;
use crate::origin::{
    BuiltClientData, TrustedFrameContext, VerifiedCeremonyOrigin, validate_frame_and_request,
};
use crate::qr::QrMatrix;
use crate::transport::{
    AuthenticatorTransport, HybridCableTransport, TransportCeremonyParams, TransportEvent,
    TransportKind, UsbHidTransport,
};
use crate::types::{
    Base64UrlBytes, DiscoverableAccount, MAX_PIN_UTF8_BYTES, SensitivePin, WebAuthnRequest,
    WebAuthnResponse,
};
use omasium_broker::CallerIdentity;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use zeroize::Zeroizing;

static CEREMONY_SEQ: AtomicU64 = AtomicU64::new(1);

/// Enforce that WebAuthn / passkey ceremonies belong exclusively to the human owner.
///
/// External agent sessions (`ExternalClient`), `OrganizeGrant`, and tab `Loan`
/// callers are unconditionally rejected (`docs/auth-extensions.md` §4.3).
pub fn require_human_owner(caller: &CallerIdentity) -> Result<(), WebAuthnError> {
    match caller {
        CallerIdentity::Owner { .. } => Ok(()),
        other => Err(WebAuthnError::HumanOnlyRequired {
            caller_kind: other.summary().kind,
        }),
    }
}

/// Authority & Private Step boundary metadata consumed by Omasium's Rust broker
/// whenever a WebAuthn ceremony is active (`docs/auth-extensions.md` §4.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CeremonyBoundary {
    /// Automatically suspend all external CLI / MCP / Agent sessions into a Private Step.
    pub suspend_external_sessions: bool,
    /// Strictly human-owner only (`true` invariant).
    pub is_human_only: bool,
    /// Active human profile (`Main`, `Studio`, etc.) owning this ceremony.
    pub profile_name: String,
    /// Whether Private Step suspension is currently active. Remains `true` even
    /// after completion until the human explicitly chooses whether to resume agents.
    pub private_step_active: bool,
}

impl CeremonyBoundary {
    /// Construct the active human-only Private Step boundary for `profile_name`.
    #[must_use]
    pub fn active_for_profile(profile_name: impl Into<String>) -> Self {
        Self {
            suspend_external_sessions: true,
            is_human_only: true,
            profile_name: profile_name.into(),
            private_step_active: true,
        }
    }
}

/// Live Hybrid / caBLE v2 QR offer displayed inside the GPUI Passkey Modal.
///
/// Redacts the raw `FIDO:/...` URI (which encodes the 16-byte QR secret) in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct HybridQrOffer {
    pub qr_matrix: QrMatrix,
    pub operation_hint: CableOperationHint,
    pub created_at_unix_secs: u64,
    fido_uri: Zeroizing<String>,
}

impl HybridQrOffer {
    /// Access the raw `FIDO:/<digits>` URI exclusively for protocol/QR verification.
    #[must_use]
    pub fn expose_fido_uri(&self) -> &str {
        self.fido_uri.as_str()
    }
}

impl fmt::Debug for HybridQrOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HybridQrOffer")
            .field("qr_matrix", &self.qr_matrix)
            .field("operation_hint", &self.operation_hint)
            .field("created_at_unix_secs", &self.created_at_unix_secs)
            .field("fido_uri", &"FIDO:/[REDACTED]")
            .finish()
    }
}

/// Exact UI state machine rendered by Omasium's Omarchy-themed GPUI Passkey Modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CeremonyPhase {
    /// Concurrent initial stage: renders the live Hybrid caBLE v2 vector QR code
    /// side-by-side with an active USB `/dev/hidraw*` security key listener.
    ChoosingTransport {
        qr: HybridQrOffer,
        usb_listening: bool,
        hybrid_ready: bool,
    },
    /// Phone scanned the QR code and Bluetooth / Noise handshake is connecting.
    HybridConnecting,
    /// Encrypted Hybrid tunnel established; awaiting biometric/screen confirmation on phone.
    HybridAwaitingPhoneConfirmation,
    /// USB/NFC security key detected and waiting for physical touch.
    UsbTouchRequired { device_name: Option<String> },
    /// Security key requires masked CTAP2 ClientPIN input with live retry count.
    PinRequired {
        retries_remaining: Option<u8>,
        last_error: Option<String>,
        min_pin_length: usize,
    },
    /// Multiple resident (discoverable) credentials exist for this `rpId`; show Account Chooser.
    AccountSelection { accounts: Vec<DiscoverableAccount> },
    /// Ceremony succeeded with a verified W3C WebAuthn credential response.
    Completed(WebAuthnResponse),
    /// Human pressed `Esc` or clicked Cancel (maps to W3C `NotAllowedError`).
    Cancelled,
    /// Human explicitly clicked `"Use Chromium dialog…"` fallback escape hatch.
    FallbackToChromium,
    /// Ceremony terminated with an error (timeout, PIN blocked, abort signal, transport error).
    Failed(WebAuthnError),
}

impl CeremonyPhase {
    /// Returns `true` when the ceremony has reached a final outcome.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed(_) | Self::Cancelled | Self::FallbackToChromium | Self::Failed(_)
        )
    }
}

/// Trusted browser-supplied context for initiating a [`WebAuthnCeremony`].
#[derive(Clone, Debug)]
pub struct CeremonyContext {
    pub caller: CallerIdentity,
    pub profile_name: String,
    pub frame: TrustedFrameContext,
    pub is_private_window: bool,
    /// Optional pre-computed Linux diagnostics (if `None`, inspected read-only at start).
    pub diagnostics: Option<LinuxPasskeyEnvironment>,
    /// Optional deterministic Unix timestamp for caBLE v2 QR payload generation.
    pub timestamp_unix_secs: Option<u64>,
}

impl CeremonyContext {
    /// Construct a standard human-owner top-level ceremony context for `profile_name` and `frame_url`.
    #[must_use]
    pub fn owner_top_level(profile_name: impl Into<String>, frame_url: impl Into<String>) -> Self {
        Self {
            caller: CallerIdentity::Owner {
                pairing_id: "local-owner".to_owned(),
                label: "human-owner".to_owned(),
            },
            profile_name: profile_name.into(),
            frame: TrustedFrameContext::top_level(frame_url),
            is_private_window: false,
            diagnostics: None,
            timestamp_unix_secs: None,
        }
    }

    /// Override caller identity (used by broker wiring & authority tests).
    #[must_use]
    pub fn with_caller(mut self, caller: CallerIdentity) -> Self {
        self.caller = caller;
        self
    }

    /// Override trusted browser frame metadata (e.g. cross-origin `<iframe>` with `Permissions-Policy`).
    #[must_use]
    pub fn with_frame(mut self, frame: TrustedFrameContext) -> Self {
        self.frame = frame;
        self
    }

    /// Provide pre-inspected Linux hardware/BlueZ diagnostics.
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: LinuxPasskeyEnvironment) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    /// Mark whether the ceremony originated from a Private window.
    #[must_use]
    pub fn with_private_window(mut self, is_private_window: bool) -> Self {
        self.is_private_window = is_private_window;
        self
    }

    /// Pin an explicit Unix timestamp for deterministic caBLE v2 QR payload generation.
    #[must_use]
    pub fn with_timestamp_unix_secs(mut self, timestamp_unix_secs: u64) -> Self {
        self.timestamp_unix_secs = Some(timestamp_unix_secs);
        self
    }
}

/// Immutable UI snapshot read by Omasium's Omarchy-themed GPUI Passkey Modal on each frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasskeyModalViewModel<'a> {
    pub ceremony_id: &'a str,
    pub header_title: &'static str,
    pub rp_id: &'a str,
    pub verified_origin: &'a str,
    pub profile_name: &'a str,
    pub is_private_window: bool,
    pub phase: &'a CeremonyPhase,
    pub boundary: &'a CeremonyBoundary,
    pub footer_diagnostic: Option<String>,
    pub can_fallback_to_chromium: bool,
}

/// Stateful pure-Rust WebAuthn ceremony engine driving Omasium's GPUI Passkey Modal.
pub struct WebAuthnCeremony {
    ceremony_id: String,
    is_create: bool,
    is_private_window: bool,
    verified_origin: VerifiedCeremonyOrigin,
    client_data: BuiltClientData,
    cable_session: CableQrSession,
    boundary: CeremonyBoundary,
    diagnostics: LinuxPasskeyEnvironment,
    phase: CeremonyPhase,
    usb_transport: Option<Box<dyn AuthenticatorTransport>>,
    hybrid_transport: Option<Box<dyn AuthenticatorTransport>>,
    active_transport: Option<TransportKind>,
}

impl WebAuthnCeremony {
    /// Start a new verified WebAuthn ceremony with caller-supplied transports
    /// (allowing concurrent USB `hidraw` + Hybrid caBLE v2 or mock transports).
    pub fn start(
        ctx: CeremonyContext,
        request: WebAuthnRequest,
        mut usb_transport: Option<Box<dyn AuthenticatorTransport>>,
        mut hybrid_transport: Option<Box<dyn AuthenticatorTransport>>,
    ) -> Result<Self, WebAuthnError> {
        // 1. Hard authority boundary: reject ALL non-human callers unconditionally.
        require_human_owner(&ctx.caller)?;

        // 2. Trusted browser-process origin, secure-context, Permissions-Policy, and rpId validation.
        let (verified_origin, client_data) = validate_frame_and_request(&ctx.frame, &request)?;

        let is_create = request.is_create();
        let operation_hint = if is_create {
            CableOperationHint::MakeCredential
        } else {
            CableOperationHint::GetAssertion
        };

        // 3. Mint real FIDO CTAP 2.2 Hybrid/caBLE v2 session + crisp GPUI vector QR matrix.
        let cable_session = match ctx.timestamp_unix_secs {
            Some(ts) => CableQrSession::generate_at(operation_hint, ts, false)?,
            None => CableQrSession::generate(operation_hint)?,
        };
        let qr_matrix = cable_session.to_qr_matrix()?;
        let qr_offer = HybridQrOffer {
            qr_matrix,
            operation_hint,
            created_at_unix_secs: cable_session.payload().current_time_unix_secs.unwrap_or(0),
            fido_uri: Zeroizing::new(cable_session.expose_fido_uri().to_owned()),
        };

        // 4. Inspect Linux hidraw/BlueZ environment for calm inline modal footer diagnostics.
        let diagnostics = ctx
            .diagnostics
            .unwrap_or_else(check_linux_passkey_environment);

        let seq = CEREMONY_SEQ.fetch_add(1, Ordering::Relaxed);
        let ceremony_id = format!("ceremony-{seq}");

        let params = TransportCeremonyParams {
            ceremony_id: ceremony_id.clone(),
            profile_name: ctx.profile_name.clone(),
            rp_id: verified_origin.rp_id.clone(),
            rp_id_hash: verified_origin.rp_id_hash,
            origin: verified_origin.origin.clone(),
            client_data: client_data.clone(),
            request,
            cable_payload: Some(cable_session.payload().clone()),
        };

        // 5. Start USB and Hybrid transports concurrently.
        let mut usb_listening = false;
        if let Some(usb) = usb_transport.as_mut() {
            usb.start(&params)?;
            usb_listening = true;
        }
        let mut hybrid_listening = false;
        if let Some(hybrid) = hybrid_transport.as_mut() {
            hybrid.start(&params)?;
            hybrid_listening = true;
        }

        // 6. Engage automatic Private Step suspension for external CLI/MCP/Agent sessions.
        let boundary = CeremonyBoundary::active_for_profile(ctx.profile_name);

        let phase = CeremonyPhase::ChoosingTransport {
            qr: qr_offer,
            usb_listening,
            hybrid_ready: hybrid_listening && diagnostics.hybrid_bluetooth_ready,
        };

        Ok(Self {
            ceremony_id,
            is_create,
            is_private_window: ctx.is_private_window,
            verified_origin,
            client_data,
            cable_session,
            boundary,
            diagnostics,
            phase,
            usb_transport,
            hybrid_transport,
            active_transport: None,
        })
    }

    /// Start a new verified WebAuthn ceremony wired with default Linux [`UsbHidTransport`]
    /// and [`HybridCableTransport`] running concurrently.
    pub fn start_with_default_transports(
        ctx: CeremonyContext,
        request: WebAuthnRequest,
    ) -> Result<Self, WebAuthnError> {
        Self::start(
            ctx,
            request,
            Some(Box::new(UsbHidTransport::new())),
            Some(Box::new(HybridCableTransport::new())),
        )
    }

    /// Advance the ceremony state machine by polling the next available event
    /// from the active (or concurrent listening) authenticator transports.
    pub fn poll(&mut self) -> &CeremonyPhase {
        if self.phase.is_terminal() {
            return &self.phase;
        }

        // Prioritize whichever transport already claimed user interaction.
        let next = match self.active_transport {
            Some(TransportKind::UsbHid) => self
                .usb_transport
                .as_mut()
                .and_then(|t| t.poll_event())
                .map(|ev| (TransportKind::UsbHid, ev)),
            Some(TransportKind::HybridCable) => self
                .hybrid_transport
                .as_mut()
                .and_then(|t| t.poll_event())
                .map(|ev| (TransportKind::HybridCable, ev)),
            None => self
                .usb_transport
                .as_mut()
                .and_then(|t| t.poll_event())
                .map(|ev| (TransportKind::UsbHid, ev))
                .or_else(|| {
                    self.hybrid_transport
                        .as_mut()
                        .and_then(|t| t.poll_event())
                        .map(|ev| (TransportKind::HybridCable, ev))
                }),
        };

        if let Some((source, event)) = next {
            self.apply_transport_event(source, event);
        }

        &self.phase
    }

    /// Submit a masked CTAP2 ClientPIN entered in the GPUI Passkey Modal.
    ///
    /// Enforces `min_pin_length` and CTAP2's 63-byte UTF-8 cap before touching
    /// the hardware key so typos too short do not waste a hardware PIN retry.
    pub fn submit_pin(&mut self, pin: SensitivePin) -> Result<&CeremonyPhase, WebAuthnError> {
        let (retries_remaining, min_pin_length) = match &self.phase {
            CeremonyPhase::PinRequired {
                retries_remaining,
                min_pin_length,
                ..
            } => (*retries_remaining, *min_pin_length),
            _ => {
                return Err(WebAuthnError::InvalidState {
                    reason: "cannot submit PIN outside PinRequired phase".to_owned(),
                });
            }
        };

        if pin.char_len() < min_pin_length {
            self.phase = CeremonyPhase::PinRequired {
                retries_remaining,
                last_error: Some(format!("PIN must be at least {min_pin_length} characters")),
                min_pin_length,
            };
            return Ok(&self.phase);
        }
        if pin.byte_len() > MAX_PIN_UTF8_BYTES {
            self.phase = CeremonyPhase::PinRequired {
                retries_remaining,
                last_error: Some(format!(
                    "PIN must not exceed {MAX_PIN_UTF8_BYTES} UTF-8 bytes"
                )),
                min_pin_length,
            };
            return Ok(&self.phase);
        }

        let target = match self.active_transport {
            Some(TransportKind::HybridCable) => self.hybrid_transport.as_mut(),
            _ => self.usb_transport.as_mut(),
        }
        .ok_or_else(|| WebAuthnError::Transport {
            reason: "no active authenticator transport available for PIN submission".to_owned(),
        })?;

        target.submit_pin(pin)?;
        Ok(self.poll())
    }

    /// Select one resident (discoverable) passkey account from the GPUI Account Chooser.
    pub fn select_account(
        &mut self,
        credential_id: &Base64UrlBytes,
    ) -> Result<&CeremonyPhase, WebAuthnError> {
        let valid_choice = match &self.phase {
            CeremonyPhase::AccountSelection { accounts } => {
                accounts.iter().any(|a| &a.credential_id == credential_id)
            }
            _ => {
                return Err(WebAuthnError::InvalidState {
                    reason: "cannot select account outside AccountSelection phase".to_owned(),
                });
            }
        };
        if !valid_choice {
            return Err(WebAuthnError::InvalidState {
                reason: "selected credential ID is not among the offered discoverable accounts"
                    .to_owned(),
            });
        }

        let target = match self.active_transport {
            Some(TransportKind::HybridCable) => self.hybrid_transport.as_mut(),
            _ => self.usb_transport.as_mut(),
        }
        .ok_or_else(|| WebAuthnError::Transport {
            reason: "no active authenticator transport available for account selection".to_owned(),
        })?;

        target.select_account(credential_id)?;
        Ok(self.poll())
    }

    /// Cancel the ceremony when the human presses `Esc` or clicks Cancel.
    ///
    /// Releases all transports and maps cleanly to W3C `NotAllowedError`.
    pub fn cancel(&mut self) -> &CeremonyPhase {
        if !self.phase.is_terminal() {
            self.cancel_all_transports();
            self.phase = CeremonyPhase::Cancelled;
        }
        &self.phase
    }

    /// Abort the ceremony when the page's `AbortSignal` fires (`AbortError`).
    pub fn abort_by_signal(&mut self) -> &CeremonyPhase {
        if !self.phase.is_terminal() {
            self.cancel_all_transports();
            self.phase = CeremonyPhase::Failed(WebAuthnError::Aborted);
        }
        &self.phase
    }

    /// Transition to timeout failure when the ceremony deadline elapses.
    pub fn timeout(&mut self) -> &CeremonyPhase {
        if !self.phase.is_terminal() {
            self.cancel_all_transports();
            self.phase = CeremonyPhase::Failed(WebAuthnError::Timeout);
        }
        &self.phase
    }

    /// Explicit `"Use Chromium dialog…"` escape hatch clicked by the human.
    ///
    /// Cancels native Rust transports and tells the JS bridge shim to replay the
    /// untouched original options into Chromium's native WebAuthn handler.
    pub fn request_chromium_fallback(&mut self) -> &CeremonyPhase {
        if !self.phase.is_terminal() {
            self.cancel_all_transports();
            self.phase = CeremonyPhase::FallbackToChromium;
        }
        &self.phase
    }

    /// Explicitly lift Private Step suspension after the ceremony has ended and
    /// the human chooses to resume external agent access (`docs/auth-extensions.md` §4.3).
    pub fn acknowledge_private_step_resume(&mut self) -> Result<(), WebAuthnError> {
        if !self.phase.is_terminal() {
            return Err(WebAuthnError::InvalidState {
                reason: "cannot resume external sessions while a passkey ceremony is active"
                    .to_owned(),
            });
        }
        self.boundary.private_step_active = false;
        self.boundary.suspend_external_sessions = false;
        Ok(())
    }

    /// Build the read-only view model consumed by the Omarchy-themed GPUI Passkey Modal.
    #[must_use]
    pub fn modal_view_model(&self) -> PasskeyModalViewModel<'_> {
        PasskeyModalViewModel {
            ceremony_id: &self.ceremony_id,
            header_title: if self.is_create {
                "Create passkey"
            } else {
                "Sign in with passkey"
            },
            rp_id: &self.verified_origin.rp_id,
            verified_origin: &self.verified_origin.origin.origin,
            profile_name: &self.boundary.profile_name,
            is_private_window: self.is_private_window,
            phase: &self.phase,
            boundary: &self.boundary,
            footer_diagnostic: self.diagnostics.modal_footer_notice(),
            can_fallback_to_chromium: !self.phase.is_terminal(),
        }
    }

    /// Produce the typed JS bridge reply once the ceremony reaches a terminal state.
    #[must_use]
    pub fn to_bridge_reply(&self) -> Option<BridgeReplyMessage> {
        match &self.phase {
            CeremonyPhase::Completed(cred) => Some(BridgeReplyMessage::Complete {
                credential: cred.clone(),
            }),
            CeremonyPhase::Cancelled => {
                Some(BridgeReplyMessage::from_error(&WebAuthnError::Cancelled))
            }
            CeremonyPhase::FallbackToChromium => Some(BridgeReplyMessage::FallbackChromium),
            CeremonyPhase::Failed(err) => Some(BridgeReplyMessage::from_error(err)),
            _ => None,
        }
    }

    #[must_use]
    pub fn ceremony_id(&self) -> &str {
        &self.ceremony_id
    }

    #[must_use]
    pub const fn phase(&self) -> &CeremonyPhase {
        &self.phase
    }

    #[must_use]
    pub const fn boundary(&self) -> &CeremonyBoundary {
        &self.boundary
    }

    #[must_use]
    pub const fn verified_origin(&self) -> &VerifiedCeremonyOrigin {
        &self.verified_origin
    }

    #[must_use]
    pub const fn client_data(&self) -> &BuiltClientData {
        &self.client_data
    }

    #[must_use]
    pub const fn cable_session(&self) -> &CableQrSession {
        &self.cable_session
    }

    #[must_use]
    pub const fn diagnostics(&self) -> &LinuxPasskeyEnvironment {
        &self.diagnostics
    }

    fn apply_transport_event(&mut self, source: TransportKind, event: TransportEvent) {
        if self.active_transport.is_none() {
            self.active_transport = Some(source);
        }

        match event {
            TransportEvent::UsbDeviceDetected { device_name } => {
                self.phase = CeremonyPhase::UsbTouchRequired {
                    device_name: Some(device_name),
                };
            }
            TransportEvent::UsbTouchRequired { device_name } => {
                self.phase = CeremonyPhase::UsbTouchRequired { device_name };
            }
            TransportEvent::HybridBluetoothConnecting => {
                self.phase = CeremonyPhase::HybridConnecting;
            }
            TransportEvent::HybridAwaitingPhoneConfirmation => {
                self.phase = CeremonyPhase::HybridAwaitingPhoneConfirmation;
            }
            TransportEvent::PinRequired {
                retries_remaining,
                last_error,
                min_pin_length,
            } => {
                self.phase = CeremonyPhase::PinRequired {
                    retries_remaining,
                    last_error,
                    min_pin_length,
                };
            }
            TransportEvent::AccountSelectionRequired { accounts } => {
                self.phase = CeremonyPhase::AccountSelection { accounts };
            }
            TransportEvent::Completed(response) => {
                self.cancel_sibling_transport(source);
                self.phase = CeremonyPhase::Completed(response);
            }
            TransportEvent::Failed(err) => {
                self.cancel_all_transports();
                self.phase = CeremonyPhase::Failed(err);
            }
        }
    }

    fn cancel_sibling_transport(&mut self, winner: TransportKind) {
        match winner {
            TransportKind::UsbHid => {
                if let Some(hybrid) = self.hybrid_transport.as_mut() {
                    hybrid.cancel();
                }
            }
            TransportKind::HybridCable => {
                if let Some(usb) = self.usb_transport.as_mut() {
                    usb.cancel();
                }
            }
        }
    }

    fn cancel_all_transports(&mut self) {
        if let Some(usb) = self.usb_transport.as_mut() {
            usb.cancel();
        }
        if let Some(hybrid) = self.hybrid_transport.as_mut() {
            hybrid.cancel();
        }
    }
}

impl Drop for WebAuthnCeremony {
    fn drop(&mut self) {
        self.cancel_all_transports();
    }
}

impl fmt::Debug for WebAuthnCeremony {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebAuthnCeremony")
            .field("ceremony_id", &self.ceremony_id)
            .field("rp_id", &self.verified_origin.rp_id)
            .field("origin", &self.verified_origin.origin.origin)
            .field("boundary", &self.boundary)
            .field("phase", &self.phase)
            .field("cable_session", &self.cable_session)
            .field("active_transport", &self.active_transport)
            .finish()
    }
}
