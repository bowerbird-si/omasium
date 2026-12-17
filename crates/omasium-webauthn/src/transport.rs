//! Pluggable authenticator transports (`UsbHidTransport`, `HybridCableTransport`,
//! and deterministic `MockAuthenticatorTransport`), plus CTAPHID packetization
//! primitives (`BWB-1691`, `docs/auth-extensions.md` §4.2).

use crate::cable::{CableDerivedKeys, CableQrPayload};
use crate::diagnostics::{LinuxPasskeyPaths, check_linux_passkey_environment_at};
use crate::error::WebAuthnError;
use crate::origin::{BuiltClientData, ValidatedOrigin};
use crate::types::{
    AssertionResponse, AuthenticatorAssertionResponse, AuthenticatorAttachment,
    AuthenticatorAttestationResponse, AuthenticatorTransportKind, Base64UrlBytes,
    DEFAULT_MIN_PIN_LENGTH, DiscoverableAccount, RegistrationResponse, SensitivePin,
    WebAuthnRequest, WebAuthnResponse,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// CTAPHID & CTAP2 Wire Constants and Packet Framing
// ---------------------------------------------------------------------------

/// Broadcast Channel ID used for `CTAPHID_INIT` negotiation.
pub const CTAPHID_BROADCAST_CID: u32 = 0xFFFF_FFFF;
/// Fixed USB HID report packet size for FIDO CTAPHID (64 bytes).
pub const CTAPHID_PACKET_SIZE: usize = 64;
/// Maximum payload bytes carried in an initialization packet (`64 - 7`).
pub const CTAPHID_INIT_PAYLOAD_LEN: usize = 57;
/// Maximum payload bytes carried in each continuation packet (`64 - 5`).
pub const CTAPHID_CONT_PAYLOAD_LEN: usize = 59;

/// CTAPHID commands (high bit `0x80` always set on initialization packets).
pub const CTAPHID_CMD_MSG: u8 = 0x83;
pub const CTAPHID_CMD_INIT: u8 = 0x86;
pub const CTAPHID_CMD_CBOR: u8 = 0x90;
pub const CTAPHID_CMD_CANCEL: u8 = 0x91;
pub const CTAPHID_CMD_ERROR: u8 = 0xBF;
pub const CTAPHID_CMD_KEEPALIVE: u8 = 0xBB;

/// CTAP2 command bytes carried inside `CTAPHID_CBOR`.
pub const CTAP2_CMD_MAKE_CREDENTIAL: u8 = 0x01;
pub const CTAP2_CMD_GET_ASSERTION: u8 = 0x02;
pub const CTAP2_CMD_GET_INFO: u8 = 0x04;
pub const CTAP2_CMD_CLIENT_PIN: u8 = 0x06;
pub const CTAP2_CMD_GET_NEXT_ASSERTION: u8 = 0x08;

/// Common CTAP2 status codes returned as the first byte of a `CTAPHID_CBOR` response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Ctap2StatusCode {
    Ok = 0x00,
    CredentialExcluded = 0x19,
    OperationDenied = 0x27,
    NoCredentials = 0x2E,
    PinInvalid = 0x31,
    PinBlocked = 0x32,
    PinAuthInvalid = 0x33,
    PinAuthBlocked = 0x34,
    PinNotSet = 0x35,
    PinRequired = 0x36,
}

impl Ctap2StatusCode {
    /// Decode a raw CTAP2 status byte if it is a known status code.
    #[must_use]
    pub const fn from_byte(code: u8) -> Option<Self> {
        match code {
            0x00 => Some(Self::Ok),
            0x19 => Some(Self::CredentialExcluded),
            0x27 => Some(Self::OperationDenied),
            0x2E => Some(Self::NoCredentials),
            0x31 => Some(Self::PinInvalid),
            0x32 => Some(Self::PinBlocked),
            0x33 => Some(Self::PinAuthInvalid),
            0x34 => Some(Self::PinAuthBlocked),
            0x35 => Some(Self::PinNotSet),
            0x36 => Some(Self::PinRequired),
            _ => None,
        }
    }
}

/// Split a CTAPHID command and payload into 64-byte USB HID initialization and
/// continuation packets per FIDO CTAPHID §11.2.4.
pub fn packetize_ctaphid_message(
    cid: u32,
    cmd: u8,
    payload: &[u8],
) -> Result<Vec<[u8; CTAPHID_PACKET_SIZE]>, WebAuthnError> {
    if (cmd & 0x80) == 0 {
        return Err(WebAuthnError::Transport {
            reason: format!("CTAPHID command 0x{cmd:02x} must have bit 7 set"),
        });
    }
    if payload.len() > 7609 {
        return Err(WebAuthnError::Transport {
            reason: format!(
                "CTAPHID payload length {} exceeds maximum 7609 bytes",
                payload.len()
            ),
        });
    }

    let mut packets = Vec::new();
    let mut init = [0u8; CTAPHID_PACKET_SIZE];
    init[0..4].copy_from_slice(&cid.to_be_bytes());
    init[4] = cmd;
    let bcnt = u16::try_from(payload.len()).map_err(|_| WebAuthnError::Transport {
        reason: "CTAPHID payload length overflowed u16".to_owned(),
    })?;
    init[5..7].copy_from_slice(&bcnt.to_be_bytes());

    let first_take = payload.len().min(CTAPHID_INIT_PAYLOAD_LEN);
    init[7..7 + first_take].copy_from_slice(&payload[..first_take]);
    packets.push(init);

    let mut offset = first_take;
    let mut seq: u8 = 0;
    while offset < payload.len() {
        let mut cont = [0u8; CTAPHID_PACKET_SIZE];
        cont[0..4].copy_from_slice(&cid.to_be_bytes());
        cont[4] = seq;
        let take = (payload.len() - offset).min(CTAPHID_CONT_PAYLOAD_LEN);
        cont[5..5 + take].copy_from_slice(&payload[offset..offset + take]);
        packets.push(cont);
        offset += take;
        seq = seq.checked_add(1).ok_or_else(|| WebAuthnError::Transport {
            reason: "CTAPHID continuation sequence overflow".to_owned(),
        })?;
    }

    Ok(packets)
}

/// Reassemble 64-byte CTAPHID packets back into `(cid, cmd, payload)`.
pub fn reassemble_ctaphid_packets(
    packets: &[[u8; CTAPHID_PACKET_SIZE]],
) -> Result<(u32, u8, Vec<u8>), WebAuthnError> {
    let Some(first) = packets.first() else {
        return Err(WebAuthnError::Transport {
            reason: "cannot reassemble empty CTAPHID packet list".to_owned(),
        });
    };
    let cid = u32::from_be_bytes([first[0], first[1], first[2], first[3]]);
    let cmd = first[4];
    if (cmd & 0x80) == 0 {
        return Err(WebAuthnError::Transport {
            reason: "first CTAPHID packet is missing initialization bit".to_owned(),
        });
    }
    let total_len = usize::from(u16::from_be_bytes([first[5], first[6]]));
    let mut out = Vec::with_capacity(total_len);
    let first_take = total_len.min(CTAPHID_INIT_PAYLOAD_LEN);
    out.extend_from_slice(&first[7..7 + first_take]);

    for (idx, pkt) in packets.iter().enumerate().skip(1) {
        if out.len() >= total_len {
            break;
        }
        let pkt_cid = u32::from_be_bytes([pkt[0], pkt[1], pkt[2], pkt[3]]);
        if pkt_cid != cid {
            return Err(WebAuthnError::Transport {
                reason: "mismatched CID in CTAPHID continuation packet".to_owned(),
            });
        }
        let expected_seq = u8::try_from(idx - 1).map_err(|_| WebAuthnError::Transport {
            reason: "CTAPHID continuation packet index exceeded u8".to_owned(),
        })?;
        if pkt[4] != expected_seq {
            return Err(WebAuthnError::Transport {
                reason: format!(
                    "out-of-order CTAPHID sequence byte (expected {expected_seq}, got {})",
                    pkt[4]
                ),
            });
        }
        let take = (total_len - out.len()).min(CTAPHID_CONT_PAYLOAD_LEN);
        out.extend_from_slice(&pkt[5..5 + take]);
    }

    if out.len() != total_len {
        return Err(WebAuthnError::Transport {
            reason: format!(
                "incomplete CTAPHID payload (expected {total_len} bytes, got {})",
                out.len()
            ),
        });
    }
    Ok((cid, cmd, out))
}

// ---------------------------------------------------------------------------
// Pluggable AuthenticatorTransport Trait
// ---------------------------------------------------------------------------

/// High-level hardware transport channel running concurrently during a ceremony.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    /// USB / NFC FIDO2 security key over Linux `/dev/hidraw*` CTAP2.
    UsbHid,
    /// Phone / tablet Hybrid caBLE v2 over BlueZ BLE + Noise WebSocket tunnel.
    HybridCable,
}

/// Verified, browser-constructed ceremony inputs passed into each transport on [`AuthenticatorTransport::start`].
#[derive(Clone)]
pub struct TransportCeremonyParams {
    pub ceremony_id: String,
    pub profile_name: String,
    pub rp_id: String,
    pub rp_id_hash: [u8; 32],
    pub origin: ValidatedOrigin,
    pub client_data: BuiltClientData,
    pub request: WebAuthnRequest,
    /// Optional caBLE v2 QR payload (secret redacted in `Debug`).
    pub cable_payload: Option<CableQrPayload>,
}

impl fmt::Debug for TransportCeremonyParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportCeremonyParams")
            .field("ceremony_id", &self.ceremony_id)
            .field("profile_name", &self.profile_name)
            .field("rp_id", &self.rp_id)
            .field("origin", &self.origin.origin)
            .field("is_create", &self.request.is_create())
            .field("cable_payload", &self.cable_payload)
            .finish()
    }
}

/// Asynchronous / event-driven progress updates emitted by an [`AuthenticatorTransport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportEvent {
    /// A USB FIDO2 security key was detected on `/dev/hidraw*`.
    UsbDeviceDetected { device_name: String },
    /// Waiting for physical human presence touch on a USB/NFC security key.
    UsbTouchRequired { device_name: Option<String> },
    /// Phone scanned the Hybrid QR code and BLE proximity / Noise handshake started.
    HybridBluetoothConnecting,
    /// Tunnel established; waiting for the user to confirm on their phone/tablet.
    HybridAwaitingPhoneConfirmation,
    /// Authenticator requires a CTAP2 ClientPIN before completing the operation.
    PinRequired {
        retries_remaining: Option<u8>,
        last_error: Option<String>,
        min_pin_length: usize,
    },
    /// Multiple discoverable (resident) credentials match this `rpId`; human must choose one.
    AccountSelectionRequired { accounts: Vec<DiscoverableAccount> },
    /// Ceremony completed with a verified W3C WebAuthn response.
    Completed(WebAuthnResponse),
    /// Transport encountered a fatal error.
    Failed(WebAuthnError),
}

/// Pluggable authenticator transport contract implemented by [`UsbHidTransport`],
/// [`HybridCableTransport`], and [`MockAuthenticatorTransport`].
pub trait AuthenticatorTransport: Send {
    /// Identify whether this transport handles USB HID or Hybrid caBLE v2.
    fn kind(&self) -> TransportKind;

    /// Begin discovery / protocol execution for a browser-verified ceremony.
    fn start(&mut self, params: &TransportCeremonyParams) -> Result<(), WebAuthnError>;

    /// Non-blocking poll for the next [`TransportEvent`] (drives GPUI frame loop & deterministic tests).
    fn poll_event(&mut self) -> Option<TransportEvent>;

    /// Deliver a user-entered [`SensitivePin`] to an authenticator awaiting CTAP2 ClientPIN.
    fn submit_pin(&mut self, pin: SensitivePin) -> Result<(), WebAuthnError>;

    /// Deliver the user's chosen discoverable credential ID from the Account Chooser.
    fn select_account(&mut self, credential_id: &Base64UrlBytes) -> Result<(), WebAuthnError>;

    /// Cancel any in-flight hardware/BLE operation and release device resources.
    fn cancel(&mut self);
}

// ---------------------------------------------------------------------------
// Concrete Linux USB HID CTAP2 Transport Adapter
// ---------------------------------------------------------------------------

/// Linux `/dev/hidraw*` CTAP2 USB/NFC authenticator transport adapter.
#[derive(Debug)]
pub struct UsbHidTransport {
    paths: LinuxPasskeyPaths,
    active_device_name: Option<String>,
    events: VecDeque<TransportEvent>,
    started: bool,
    cancelled: bool,
}

impl UsbHidTransport {
    /// Construct using standard Linux `/dev` and `/sys/class/hidraw` paths.
    #[must_use]
    pub fn new() -> Self {
        Self::with_paths(LinuxPasskeyPaths::system_default())
    }

    /// Construct with injectable Linux paths for deterministic testing.
    #[must_use]
    pub fn with_paths(paths: LinuxPasskeyPaths) -> Self {
        Self {
            paths,
            active_device_name: None,
            events: VecDeque::new(),
            started: false,
            cancelled: false,
        }
    }

    /// Name of the currently attached accessible FIDO `/dev/hidraw*` device, if any.
    #[must_use]
    pub fn active_device_name(&self) -> Option<&str> {
        self.active_device_name.as_deref()
    }

    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// Re-scan `/dev/hidraw*` for hot-plugged FIDO2 keys while the modal stays open.
    pub fn rescan_devices(&mut self) {
        if self.cancelled || !self.started {
            return;
        }
        let env = check_linux_passkey_environment_at(&self.paths);
        if let Some(dev) = env.accessible_fido_devices().next() {
            let label = dev.device_name.clone().unwrap_or_else(|| dev.name.clone());
            if self.active_device_name.as_deref() != Some(label.as_str()) {
                self.active_device_name = Some(label.clone());
                self.events.push_back(TransportEvent::UsbDeviceDetected {
                    device_name: label.clone(),
                });
                self.events.push_back(TransportEvent::UsbTouchRequired {
                    device_name: Some(label),
                });
            }
        }
    }
}

impl Default for UsbHidTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthenticatorTransport for UsbHidTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::UsbHid
    }

    fn start(&mut self, _params: &TransportCeremonyParams) -> Result<(), WebAuthnError> {
        self.started = true;
        self.cancelled = false;
        self.events.clear();
        self.active_device_name = None;
        self.rescan_devices();
        Ok(())
    }

    fn poll_event(&mut self) -> Option<TransportEvent> {
        if self.cancelled {
            return None;
        }
        self.events.pop_front()
    }

    fn submit_pin(&mut self, _pin: SensitivePin) -> Result<(), WebAuthnError> {
        if !self.started || self.cancelled {
            return Err(WebAuthnError::InvalidState {
                reason: "USB HID transport is not active".to_owned(),
            });
        }
        if self.active_device_name.is_none() {
            return Err(WebAuthnError::Transport {
                reason: "no accessible FIDO2 USB security key attached".to_owned(),
            });
        }
        Ok(())
    }

    fn select_account(&mut self, _credential_id: &Base64UrlBytes) -> Result<(), WebAuthnError> {
        if !self.started || self.cancelled {
            return Err(WebAuthnError::InvalidState {
                reason: "USB HID transport is not active".to_owned(),
            });
        }
        Ok(())
    }

    fn cancel(&mut self) {
        self.cancelled = true;
        self.events.clear();
        self.active_device_name = None;
    }
}

// ---------------------------------------------------------------------------
// Concrete Hybrid / caBLE v2 Transport Adapter
// ---------------------------------------------------------------------------

/// Lifecycle stage tracked by [`HybridCableTransport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HybridTransportStage {
    Idle,
    AwaitingQrScan,
    BluetoothConnecting,
    AwaitingPhoneConfirmation,
    Completed,
    Cancelled,
}

/// FIDO CTAP 2.2 Hybrid / caBLE v2 transport adapter (BlueZ BLE + Noise WebSocket tunnel).
pub struct HybridCableTransport {
    paths: LinuxPasskeyPaths,
    stage: HybridTransportStage,
    derived_keys: Option<CableDerivedKeys>,
    bluez_ready: bool,
    events: VecDeque<TransportEvent>,
}

impl HybridCableTransport {
    /// Construct using standard Linux BlueZ / D-Bus paths.
    #[must_use]
    pub fn new() -> Self {
        Self::with_paths(LinuxPasskeyPaths::system_default())
    }

    /// Construct with injectable Linux paths for deterministic testing.
    #[must_use]
    pub fn with_paths(paths: LinuxPasskeyPaths) -> Self {
        Self {
            paths,
            stage: HybridTransportStage::Idle,
            derived_keys: None,
            bluez_ready: false,
            events: VecDeque::new(),
        }
    }

    #[must_use]
    pub const fn stage(&self) -> HybridTransportStage {
        self.stage
    }

    #[must_use]
    pub const fn is_bluez_ready(&self) -> bool {
        self.bluez_ready
    }

    /// Notify the transport that a matching caBLE v2 BLE advertisement was observed
    /// via BlueZ and the Noise tunnel handshake has begun.
    pub fn on_ble_advert_matched(&mut self) {
        if self.stage == HybridTransportStage::AwaitingQrScan {
            self.stage = HybridTransportStage::BluetoothConnecting;
            self.events
                .push_back(TransportEvent::HybridBluetoothConnecting);
        }
    }

    /// Notify the transport that the encrypted Noise WebSocket tunnel completed
    /// and the phone is prompting the user for biometric/screen-lock confirmation.
    pub fn on_tunnel_established(&mut self) {
        if self.stage == HybridTransportStage::BluetoothConnecting {
            self.stage = HybridTransportStage::AwaitingPhoneConfirmation;
            self.events
                .push_back(TransportEvent::HybridAwaitingPhoneConfirmation);
        }
    }

    /// Deliver a completed credential assertion/registration received over the Noise tunnel.
    pub fn on_tunnel_response(&mut self, response: WebAuthnResponse) {
        if self.stage != HybridTransportStage::Cancelled {
            self.stage = HybridTransportStage::Completed;
            self.events.push_back(TransportEvent::Completed(response));
        }
    }
}

impl Default for HybridCableTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for HybridCableTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HybridCableTransport")
            .field("stage", &self.stage)
            .field("bluez_ready", &self.bluez_ready)
            .field("derived_keys", &self.derived_keys)
            .finish()
    }
}

impl AuthenticatorTransport for HybridCableTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::HybridCable
    }

    fn start(&mut self, params: &TransportCeremonyParams) -> Result<(), WebAuthnError> {
        let env = check_linux_passkey_environment_at(&self.paths);
        self.bluez_ready = env.hybrid_bluetooth_ready;
        self.events.clear();
        if let Some(payload) = &params.cable_payload {
            self.derived_keys = Some(CableDerivedKeys::derive_from_qr_secret(&payload.qr_secret)?);
        }
        self.stage = HybridTransportStage::AwaitingQrScan;
        Ok(())
    }

    fn poll_event(&mut self) -> Option<TransportEvent> {
        if self.stage == HybridTransportStage::Cancelled {
            return None;
        }
        self.events.pop_front()
    }

    fn submit_pin(&mut self, _pin: SensitivePin) -> Result<(), WebAuthnError> {
        Err(WebAuthnError::InvalidState {
            reason: "Hybrid caBLE v2 authenticators perform user verification on the phone"
                .to_owned(),
        })
    }

    fn select_account(&mut self, _credential_id: &Base64UrlBytes) -> Result<(), WebAuthnError> {
        Err(WebAuthnError::InvalidState {
            reason: "Hybrid caBLE v2 authenticators perform account selection on the phone"
                .to_owned(),
        })
    }

    fn cancel(&mut self) {
        self.stage = HybridTransportStage::Cancelled;
        self.derived_keys = None;
        self.events.clear();
    }
}

// ---------------------------------------------------------------------------
// Deterministic MockAuthenticatorTransport (for Unit & Integration Tests)
// ---------------------------------------------------------------------------

/// Shared inspection log allowing tests to verify lifecycle hooks after passing
/// a [`MockAuthenticatorTransport`] into a ceremony.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MockTransportAudit {
    pub started: bool,
    pub cancelled: bool,
    pub pin_attempts: usize,
    pub selected_credential_id: Option<Base64UrlBytes>,
}

/// Scripted deterministic behavior for [`MockAuthenticatorTransport`].
pub enum MockScenario {
    /// Emit queued events verbatim (and optionally synthesize a response at completion).
    Scripted { events: VecDeque<TransportEvent> },
    /// USB touch -> complete immediately (register or sign-in).
    UsbTouchComplete {
        device_name: String,
        credential_id: Base64UrlBytes,
        user_handle: Option<Base64UrlBytes>,
    },
    /// USB key requiring a ClientPIN with live retry countdown before completing.
    UsbPinChallenge {
        device_name: String,
        expected_pin: SensitivePin,
        retries_remaining: u8,
        min_pin_length: usize,
        credential_id: Base64UrlBytes,
        user_handle: Option<Base64UrlBytes>,
    },
    /// USB key with multiple resident accounts requiring Account Chooser selection.
    UsbAccountChooser {
        device_name: String,
        accounts: Vec<DiscoverableAccount>,
    },
    /// Hybrid phone QR flow: BLE connecting -> phone confirm -> complete.
    HybridPhoneConfirm {
        credential_id: Base64UrlBytes,
        user_handle: Option<Base64UrlBytes>,
    },
    /// Idle listener (e.g. second concurrent transport that stays quiet while the other wins).
    Idle,
}

impl fmt::Debug for MockScenario {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scripted { events } => f
                .debug_struct("Scripted")
                .field("queued_events", &events.len())
                .finish(),
            Self::UsbTouchComplete { device_name, .. } => f
                .debug_struct("UsbTouchComplete")
                .field("device_name", device_name)
                .finish(),
            Self::UsbPinChallenge {
                device_name,
                expected_pin,
                retries_remaining,
                min_pin_length,
                ..
            } => f
                .debug_struct("UsbPinChallenge")
                .field("device_name", device_name)
                .field("expected_pin", expected_pin)
                .field("retries_remaining", retries_remaining)
                .field("min_pin_length", min_pin_length)
                .finish(),
            Self::UsbAccountChooser {
                device_name,
                accounts,
            } => f
                .debug_struct("UsbAccountChooser")
                .field("device_name", device_name)
                .field("account_count", &accounts.len())
                .finish(),
            Self::HybridPhoneConfirm { .. } => f.write_str("HybridPhoneConfirm"),
            Self::Idle => f.write_str("Idle"),
        }
    }
}

/// Deterministic authenticator transport for testing every GPUI Passkey Modal flow.
pub struct MockAuthenticatorTransport {
    kind: TransportKind,
    scenario: MockScenario,
    params: Option<TransportCeremonyParams>,
    events: VecDeque<TransportEvent>,
    audit: Arc<Mutex<MockTransportAudit>>,
}

impl MockAuthenticatorTransport {
    /// Create a mock transport with an inspectable [`MockTransportAudit`] handle.
    #[must_use]
    pub fn new(
        kind: TransportKind,
        scenario: MockScenario,
    ) -> (Self, Arc<Mutex<MockTransportAudit>>) {
        let audit = Arc::new(Mutex::new(MockTransportAudit::default()));
        let transport = Self {
            kind,
            scenario,
            params: None,
            events: VecDeque::new(),
            audit: Arc::clone(&audit),
        };
        (transport, audit)
    }

    /// Convenience: idle transport that listens without seizing the ceremony.
    #[must_use]
    pub fn idle(kind: TransportKind) -> (Self, Arc<Mutex<MockTransportAudit>>) {
        Self::new(kind, MockScenario::Idle)
    }

    /// Convenience: USB key that detects, requests touch, and completes.
    #[must_use]
    pub fn usb_touch_complete(
        device_name: impl Into<String>,
        credential_id: Base64UrlBytes,
        user_handle: Option<Base64UrlBytes>,
    ) -> (Self, Arc<Mutex<MockTransportAudit>>) {
        Self::new(
            TransportKind::UsbHid,
            MockScenario::UsbTouchComplete {
                device_name: device_name.into(),
                credential_id,
                user_handle,
            },
        )
    }

    /// Convenience: USB key requiring a ClientPIN with retry countdown.
    #[must_use]
    pub fn usb_pin_challenge(
        device_name: impl Into<String>,
        expected_pin: SensitivePin,
        retries_remaining: u8,
        min_pin_length: usize,
        credential_id: Base64UrlBytes,
        user_handle: Option<Base64UrlBytes>,
    ) -> (Self, Arc<Mutex<MockTransportAudit>>) {
        Self::new(
            TransportKind::UsbHid,
            MockScenario::UsbPinChallenge {
                device_name: device_name.into(),
                expected_pin,
                retries_remaining,
                min_pin_length,
                credential_id,
                user_handle,
            },
        )
    }

    /// Convenience: USB key offering multiple discoverable (resident) accounts.
    #[must_use]
    pub fn usb_account_chooser(
        device_name: impl Into<String>,
        accounts: Vec<DiscoverableAccount>,
    ) -> (Self, Arc<Mutex<MockTransportAudit>>) {
        Self::new(
            TransportKind::UsbHid,
            MockScenario::UsbAccountChooser {
                device_name: device_name.into(),
                accounts,
            },
        )
    }

    /// Convenience: Hybrid phone QR scan -> BLE connecting -> phone confirm -> complete.
    #[must_use]
    pub fn hybrid_phone_confirm(
        credential_id: Base64UrlBytes,
        user_handle: Option<Base64UrlBytes>,
    ) -> (Self, Arc<Mutex<MockTransportAudit>>) {
        Self::new(
            TransportKind::HybridCable,
            MockScenario::HybridPhoneConfirm {
                credential_id,
                user_handle,
            },
        )
    }

    /// Convenience: arbitrary scripted event sequence.
    #[must_use]
    pub fn scripted(
        kind: TransportKind,
        events: impl IntoIterator<Item = TransportEvent>,
    ) -> (Self, Arc<Mutex<MockTransportAudit>>) {
        Self::new(
            kind,
            MockScenario::Scripted {
                events: events.into_iter().collect(),
            },
        )
    }
}

impl fmt::Debug for MockAuthenticatorTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockAuthenticatorTransport")
            .field("kind", &self.kind)
            .field("scenario", &self.scenario)
            .field("queued_events", &self.events.len())
            .finish()
    }
}

impl AuthenticatorTransport for MockAuthenticatorTransport {
    fn kind(&self) -> TransportKind {
        self.kind
    }

    fn start(&mut self, params: &TransportCeremonyParams) -> Result<(), WebAuthnError> {
        self.params = Some(params.clone());
        self.events.clear();
        if let Ok(mut audit) = self.audit.lock() {
            audit.started = true;
            audit.cancelled = false;
        }

        match &mut self.scenario {
            MockScenario::Scripted { events } => {
                while let Some(ev) = events.pop_front() {
                    self.events.push_back(ev);
                }
            }
            MockScenario::UsbTouchComplete {
                device_name,
                credential_id,
                user_handle,
            } => {
                self.events.push_back(TransportEvent::UsbTouchRequired {
                    device_name: Some(device_name.clone()),
                });
                let response = synthesize_response(
                    params,
                    credential_id.clone(),
                    user_handle.clone(),
                    vec![AuthenticatorTransportKind::Usb],
                );
                self.events.push_back(TransportEvent::Completed(response));
            }
            MockScenario::UsbPinChallenge {
                retries_remaining,
                min_pin_length,
                ..
            } => {
                self.events.push_back(TransportEvent::PinRequired {
                    retries_remaining: Some(*retries_remaining),
                    last_error: None,
                    min_pin_length: *min_pin_length,
                });
            }
            MockScenario::UsbAccountChooser {
                device_name,
                accounts,
            } => {
                self.events.push_back(TransportEvent::UsbTouchRequired {
                    device_name: Some(device_name.clone()),
                });
                self.events
                    .push_back(TransportEvent::AccountSelectionRequired {
                        accounts: accounts.clone(),
                    });
            }
            MockScenario::HybridPhoneConfirm {
                credential_id,
                user_handle,
            } => {
                self.events
                    .push_back(TransportEvent::HybridBluetoothConnecting);
                self.events
                    .push_back(TransportEvent::HybridAwaitingPhoneConfirmation);
                let response = synthesize_response(
                    params,
                    credential_id.clone(),
                    user_handle.clone(),
                    vec![
                        AuthenticatorTransportKind::Hybrid,
                        AuthenticatorTransportKind::Internal,
                    ],
                );
                self.events.push_back(TransportEvent::Completed(response));
            }
            MockScenario::Idle => {}
        }

        Ok(())
    }

    fn poll_event(&mut self) -> Option<TransportEvent> {
        if self.audit.lock().is_ok_and(|a| a.cancelled) {
            return None;
        }
        self.events.pop_front()
    }

    fn submit_pin(&mut self, pin: SensitivePin) -> Result<(), WebAuthnError> {
        if let Ok(mut audit) = self.audit.lock() {
            audit.pin_attempts += 1;
        }
        let Some(params) = self.params.clone() else {
            return Err(WebAuthnError::InvalidState {
                reason: "mock transport was not started".to_owned(),
            });
        };

        match &mut self.scenario {
            MockScenario::UsbPinChallenge {
                device_name,
                expected_pin,
                retries_remaining,
                min_pin_length,
                credential_id,
                user_handle,
            } => {
                if pin.constant_time_eq(expected_pin.expose_secret()) {
                    self.events.push_back(TransportEvent::UsbTouchRequired {
                        device_name: Some(device_name.clone()),
                    });
                    let response = synthesize_response(
                        &params,
                        credential_id.clone(),
                        user_handle.clone(),
                        vec![AuthenticatorTransportKind::Usb],
                    );
                    self.events.push_back(TransportEvent::Completed(response));
                } else {
                    *retries_remaining = retries_remaining.saturating_sub(1);
                    if *retries_remaining == 0 {
                        self.events
                            .push_back(TransportEvent::Failed(WebAuthnError::PinBlocked));
                    } else {
                        self.events.push_back(TransportEvent::PinRequired {
                            retries_remaining: Some(*retries_remaining),
                            last_error: Some(format!(
                                "Incorrect PIN ({} attempt{} remaining)",
                                *retries_remaining,
                                if *retries_remaining == 1 { "" } else { "s" }
                            )),
                            min_pin_length: *min_pin_length,
                        });
                    }
                }
                Ok(())
            }
            _ => Err(WebAuthnError::InvalidState {
                reason: "mock transport is not expecting a PIN".to_owned(),
            }),
        }
    }

    fn select_account(&mut self, credential_id: &Base64UrlBytes) -> Result<(), WebAuthnError> {
        let Some(params) = self.params.clone() else {
            return Err(WebAuthnError::InvalidState {
                reason: "mock transport was not started".to_owned(),
            });
        };

        match &self.scenario {
            MockScenario::UsbAccountChooser { accounts, .. } => {
                let Some(chosen) = accounts.iter().find(|a| &a.credential_id == credential_id)
                else {
                    return Err(WebAuthnError::InvalidState {
                        reason: "selected credential_id is not in offered accounts".to_owned(),
                    });
                };
                if let Ok(mut audit) = self.audit.lock() {
                    audit.selected_credential_id = Some(chosen.credential_id.clone());
                }
                let response = build_synthetic_assertion_response(
                    &params,
                    chosen.credential_id.clone(),
                    Some(chosen.user_id.clone()),
                );
                self.events.push_back(TransportEvent::Completed(response));
                Ok(())
            }
            _ => Err(WebAuthnError::InvalidState {
                reason: "mock transport is not expecting account selection".to_owned(),
            }),
        }
    }

    fn cancel(&mut self) {
        self.events.clear();
        if let Ok(mut audit) = self.audit.lock() {
            audit.cancelled = true;
        }
    }
}

/// Build a spec-shaped `RegistrationResponse` bound to `params.client_data` and `params.rp_id_hash`.
#[must_use]
pub fn build_synthetic_registration_response(
    params: &TransportCeremonyParams,
    credential_id: Base64UrlBytes,
    transports: Vec<AuthenticatorTransportKind>,
) -> WebAuthnResponse {
    // 37-byte minimal authenticatorData: rpIdHash (32) || flags (UP|UV = 0x05) || signCount (4)
    let mut auth_data = Vec::with_capacity(37);
    auth_data.extend_from_slice(&params.rp_id_hash);
    auth_data.push(0x05); // UP | UV
    auth_data.extend_from_slice(&1u32.to_be_bytes());

    let mut attestation_object = Vec::new();
    let att_map = ciborium::Value::Map(vec![
        (
            ciborium::Value::Text("fmt".to_owned()),
            ciborium::Value::Text("none".to_owned()),
        ),
        (
            ciborium::Value::Text("attStmt".to_owned()),
            ciborium::Value::Map(Vec::new()),
        ),
        (
            ciborium::Value::Text("authData".to_owned()),
            ciborium::Value::Bytes(auth_data.clone()),
        ),
    ]);
    let _ = ciborium::into_writer(&att_map, &mut attestation_object);

    let id = credential_id.to_base64url();
    WebAuthnResponse::Registration(RegistrationResponse {
        id,
        raw_id: credential_id,
        cred_type: "public-key".to_owned(),
        authenticator_attachment: Some(AuthenticatorAttachment::CrossPlatform),
        response: AuthenticatorAttestationResponse {
            client_data_json: Base64UrlBytes::new(params.client_data.json_bytes.clone()),
            attestation_object: Base64UrlBytes::new(attestation_object),
            transports,
            authenticator_data: Some(Base64UrlBytes::new(auth_data)),
            public_key: None,
            public_key_algorithm: Some(-7),
        },
        client_extension_results: Default::default(),
    })
}

/// Build a spec-shaped `AssertionResponse` bound to `params.client_data` and `params.rp_id_hash`.
#[must_use]
pub fn build_synthetic_assertion_response(
    params: &TransportCeremonyParams,
    credential_id: Base64UrlBytes,
    user_handle: Option<Base64UrlBytes>,
) -> WebAuthnResponse {
    let mut auth_data = Vec::with_capacity(37);
    auth_data.extend_from_slice(&params.rp_id_hash);
    auth_data.push(0x05); // UP | UV
    auth_data.extend_from_slice(&1u32.to_be_bytes());

    // Deterministic synthetic signature payload bound to authData || clientDataHash.
    let mut sig_input = Vec::with_capacity(auth_data.len() + 32);
    sig_input.extend_from_slice(&auth_data);
    sig_input.extend_from_slice(&params.client_data.hash);
    let sig_digest = crate::origin::sha256_bytes(&sig_input);

    let id = credential_id.to_base64url();
    WebAuthnResponse::Assertion(AssertionResponse {
        id,
        raw_id: credential_id,
        cred_type: "public-key".to_owned(),
        authenticator_attachment: Some(AuthenticatorAttachment::CrossPlatform),
        response: AuthenticatorAssertionResponse {
            client_data_json: Base64UrlBytes::new(params.client_data.json_bytes.clone()),
            authenticator_data: Base64UrlBytes::new(auth_data),
            signature: Base64UrlBytes::new(sig_digest.to_vec()),
            user_handle,
        },
        client_extension_results: Default::default(),
    })
}

fn synthesize_response(
    params: &TransportCeremonyParams,
    credential_id: Base64UrlBytes,
    user_handle: Option<Base64UrlBytes>,
    transports: Vec<AuthenticatorTransportKind>,
) -> WebAuthnResponse {
    if params.request.is_create() {
        build_synthetic_registration_response(params, credential_id, transports)
    } else {
        build_synthetic_assertion_response(params, credential_id, user_handle)
    }
}

/// Default minimum PIN length helper re-export for transport callers.
#[must_use]
pub const fn default_min_pin_length() -> usize {
    DEFAULT_MIN_PIN_LENGTH
}
