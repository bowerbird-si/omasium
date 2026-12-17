//! Pure-Rust Native WebAuthn Engine for Omasium's Omarchy-themed GPUI Passkey
//! Modal (`BWB-1691`, `docs/auth-extensions.md` §4.1–§4.3).
//!
//! Architecture highlights:
//! - **Trusted Browser-Process Origin & `rpId` Validation ([`origin`]):** Never
//!   trusts page-supplied origin strings; enforces W3C Secure Contexts, Public
//!   Suffix List (`addr`/`psl`) registrable domain suffix rules, IP-spoofing
//!   rejection, `Permissions-Policy` cross-origin checks, and canonical
//!   `clientDataJSON` + `SHA-256` digests.
//! - **FIDO CTAP 2.2 §11.4 Hybrid / caBLE v2 & Native Vector QR ([`cable`], [`qr`]):**
//!   Generates real ephemeral P-256 compressed keys (`ring`), 16-byte random QR
//!   secrets, canonical CBOR + base-10 `FIDO:/...` URIs, HKDF-SHA256 derived
//!   session keys, and exact ISO/IEC 18004 boolean QR matrices (`QrMatrix`) for
//!   zero-dependency vector rendering in GPUI.
//! - **GPUI Passkey Modal State Machine ([`ceremony`]):** Runs Hybrid QR and
//!   USB `/dev/hidraw*` CTAP2 concurrently, drives masked PIN entry with retry
//!   counters, multi-account resident-key Account Chooser, `Esc` cancellation
//!   (`NotAllowedError`), `"Use Chromium dialog…"` fallback, human-only
//!   enforcement, and automatic Private Step suspension of external agents.
//! - **Linux Hardware & BlueZ Diagnostics + Document-Start V8 Shim ([`diagnostics`], [`bridge`]):**
//!   Read-only `/dev/hidraw*` (including HID Usage Page `0xF1D0` detection) and
//!   BlueZ checks with calm 1-line Arch/Omarchy remediations, plus the
//!   document-start JS interceptor injected by `omasium-cef`.

pub mod bridge;
pub mod cable;
pub mod ceremony;
pub mod diagnostics;
pub mod error;
pub mod origin;
pub mod qr;
pub mod transport;
pub mod types;

pub use bridge::{
    BridgeCancelMessage, BridgeInvokeMessage, BridgeOperationKind, BridgeReplyMessage,
    DEFAULT_BRIDGE_GLOBAL, WebAuthnBridgeConfig, webauthn_bridge_js,
    webauthn_bridge_js_with_config,
};
pub use cable::{
    ASSIGNED_TUNNEL_SERVER_DOMAINS, CableDerivedKeys, CableEphemeralKeyPair, CableOperationHint,
    CableQrPayload, CableQrSession, DEFAULT_ASSIGNED_TUNNEL_DOMAINS, FIDO_QR_URI_PREFIX, QrSecret,
    assigned_tunnel_server_domain, compress_p256_uncompressed, decode_fido_decimal_chunks,
    decode_fido_qr_uri, encode_fido_decimal_chunks, encode_fido_qr_uri,
};
pub use ceremony::{
    CeremonyBoundary, CeremonyContext, CeremonyPhase, HybridQrOffer, PasskeyModalViewModel,
    WebAuthnCeremony, require_human_owner,
};
pub use diagnostics::{
    BluetoothControllerStatus, FIDO_HID_USAGE_PAGE, HidrawNodeStatus, LinuxPasskeyEnvironment,
    LinuxPasskeyPaths, check_linux_passkey_environment, check_linux_passkey_environment_at,
    report_descriptor_has_fido_usage_page,
};
pub use error::WebAuthnError;
pub use origin::{
    BuiltClientData, ClientDataType, CollectedClientData, TrustedFrameContext, ValidatedOrigin,
    VerifiedCeremonyOrigin, build_client_data, sha256_bytes, validate_frame_and_request,
    validate_origin, validate_rp_id,
};
pub use qr::{DEFAULT_QUIET_ZONE, QrEccLevel, QrMatrix, QrModuleRun};
pub use transport::{
    AuthenticatorTransport, CTAP2_CMD_CLIENT_PIN, CTAP2_CMD_GET_ASSERTION, CTAP2_CMD_GET_INFO,
    CTAP2_CMD_GET_NEXT_ASSERTION, CTAP2_CMD_MAKE_CREDENTIAL, CTAPHID_BROADCAST_CID,
    CTAPHID_CMD_CANCEL, CTAPHID_CMD_CBOR, CTAPHID_CMD_ERROR, CTAPHID_CMD_INIT,
    CTAPHID_CMD_KEEPALIVE, CTAPHID_CMD_MSG, CTAPHID_PACKET_SIZE, Ctap2StatusCode,
    HybridCableTransport, HybridTransportStage, MockAuthenticatorTransport, MockScenario,
    MockTransportAudit, TransportCeremonyParams, TransportEvent, TransportKind, UsbHidTransport,
    build_synthetic_assertion_response, build_synthetic_registration_response,
    packetize_ctaphid_message, reassemble_ctaphid_packets,
};
pub use types::{
    AssertionResponse, AttestationConveyancePreference, AuthenticationExtensionsClientInputs,
    AuthenticationExtensionsClientOutputs, AuthenticatorAssertionResponse, AuthenticatorAttachment,
    AuthenticatorAttestationResponse, AuthenticatorSelectionCriteria, AuthenticatorTransportKind,
    Base64UrlBytes, CredentialDescriptor, CredentialPropertiesOutput, DEFAULT_MIN_PIN_LENGTH,
    DEFAULT_TIMEOUT_MS, DiscoverableAccount, MAX_PIN_UTF8_BYTES, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
    PubKeyCredParam, PublicKeyCreationOptions, PublicKeyCredentialCreationOptionsJSON,
    PublicKeyCredentialHint, PublicKeyCredentialRequestOptionsJSON, PublicKeyRequestOptions,
    RegistrationResponse, RelyingPartyEntity, ResidentKeyRequirement, SensitivePin, UserEntity,
    UserVerificationRequirement, WebAuthnRequest, WebAuthnResponse,
};
