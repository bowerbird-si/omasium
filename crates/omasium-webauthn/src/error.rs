//! Error types for `omasium-webauthn` mapped cleanly to W3C WebAuthn Level 3
//! `DOMException` error names (`docs/auth-extensions.md` §4.2–§4.3).

use thiserror::Error;

/// Unified error type returned by origin validation, CTAP/caBLE codecs,
/// authenticator transports, and the GPUI passkey ceremony state machine.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum WebAuthnError {
    /// Non-human caller (external agent, organize grant, or loan) attempted
    /// to invoke or observe a WebAuthn ceremony (`docs/auth-extensions.md` §4.3).
    #[error("passkey ceremonies are human-owner only; rejected caller kind '{caller_kind}'")]
    HumanOnlyRequired { caller_kind: String },

    /// Calling frame URL could not be parsed into a valid web origin.
    #[error("invalid browser origin '{raw}': {reason}")]
    InvalidOrigin { raw: String, reason: String },

    /// Calling frame is not a W3C secure context (`https://`, `http://localhost`,
    /// `http://127.0.0.1`, or `http://[::1]`).
    #[error("insecure WebAuthn origin '{origin}': {reason}")]
    InsecureOrigin { origin: String, reason: String },

    /// Requested `rpId` is a Public Suffix List entry (e.g. `com`, `co.uk`, `github.io`).
    #[error("rpId '{rp_id}' is a public suffix and cannot be used as a Relying Party ID")]
    PublicSuffixRpId { rp_id: String },

    /// Requested `rpId` is not a valid registrable domain suffix of the trusted frame host
    /// or attempts IP-address `rpId` spoofing.
    #[error("invalid rpId '{rp_id}' for origin host '{origin_host}': {reason}")]
    InvalidRpId {
        rp_id: String,
        origin_host: String,
        reason: String,
    },

    /// Cross-origin `<iframe>` call lacked required `Permissions-Policy` authorization.
    #[error("cross-origin WebAuthn {operation} blocked by Permissions-Policy for '{origin}'")]
    CrossOriginNotAllowed {
        operation: &'static str,
        origin: String,
    },

    /// Malformed or incomplete W3C WebAuthn request JSON.
    #[error("invalid WebAuthn request: {reason}")]
    InvalidRequest { reason: String },

    /// Unsupported credential algorithm or authenticator requirement.
    #[error("unsupported WebAuthn parameters: {reason}")]
    NotSupported { reason: String },

    /// Operation denied by user or authenticator policy (`NotAllowedError`).
    #[error("WebAuthn operation not allowed: {reason}")]
    NotAllowed { reason: String },

    /// Human explicitly cancelled the passkey modal (`Esc` or Cancel button).
    #[error("WebAuthn ceremony cancelled by user")]
    Cancelled,

    /// Page aborted the ceremony via `AbortController` / `AbortSignal`.
    #[error("WebAuthn ceremony aborted by signal")]
    Aborted,

    /// Ceremony timed out waiting for user presence or phone confirmation.
    #[error("WebAuthn ceremony timed out")]
    Timeout,

    /// Authenticator or ceremony state mismatch (e.g. `excludeCredentials` already present,
    /// or PIN/account submitted in the wrong modal phase).
    #[error("invalid WebAuthn state: {reason}")]
    InvalidState { reason: String },

    /// Security key PIN was rejected; retries may remain.
    #[error("incorrect security key PIN")]
    PinInvalid { retries_remaining: Option<u8> },

    /// Security key PIN is blocked or locked after too many failed attempts.
    #[error("security key PIN is blocked; reset or re-insert the authenticator")]
    PinBlocked,

    /// Cryptographic primitive failure (P-256 key generation, RNG, HKDF, or hashing).
    #[error("WebAuthn cryptographic error: {reason}")]
    Crypto { reason: String },

    /// FIDO CTAP 2.2 Hybrid / caBLE v2 payload encoding or decoding error.
    #[error("caBLE v2 payload error: {reason}")]
    Cable { reason: String },

    /// QR code matrix encoding error.
    #[error("QR matrix encoding error: {reason}")]
    Qr { reason: String },

    /// Hardware USB HID or Hybrid Bluetooth/tunnel transport failure.
    #[error("authenticator transport error: {reason}")]
    Transport { reason: String },
}

impl WebAuthnError {
    /// Map this error to the standard W3C WebAuthn Level 3 `DOMException` name
    /// expected by page JavaScript.
    #[must_use]
    pub const fn dom_exception_name(&self) -> &'static str {
        match self {
            Self::InvalidOrigin { .. }
            | Self::InsecureOrigin { .. }
            | Self::PublicSuffixRpId { .. }
            | Self::InvalidRpId { .. } => "SecurityError",
            Self::HumanOnlyRequired { .. }
            | Self::CrossOriginNotAllowed { .. }
            | Self::NotAllowed { .. }
            | Self::Cancelled
            | Self::Timeout
            | Self::PinInvalid { .. }
            | Self::PinBlocked
            | Self::Transport { .. } => "NotAllowedError",
            Self::Aborted => "AbortError",
            Self::InvalidRequest { .. } => "TypeError",
            Self::NotSupported { .. } => "NotSupportedError",
            Self::InvalidState { .. } => "InvalidStateError",
            Self::Crypto { .. } | Self::Cable { .. } | Self::Qr { .. } => "UnknownError",
        }
    }
}
