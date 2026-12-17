//! W3C WebAuthn Level 3 JSON request/response types, base64url binary wrappers,
//! discoverable account records, and redacted PIN handling (`BWB-1691`).

use crate::error::WebAuthnError;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use zeroize::Zeroizing;

/// Default WebAuthn ceremony timeout when a Relying Party omits `timeout` (60 seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
/// Lower bound applied to normalized ceremony timeouts (10 seconds).
pub const MIN_TIMEOUT_MS: u64 = 10_000;
/// Upper bound applied to normalized ceremony timeouts (5 minutes).
pub const MAX_TIMEOUT_MS: u64 = 300_000;
/// Minimum CTAP2 ClientPIN length in Unicode code points (CTAP 2.1 §6.5.5.7).
pub const DEFAULT_MIN_PIN_LENGTH: usize = 4;
/// Maximum CTAP2 ClientPIN length in UTF-8 bytes (CTAP 2.1 §6.5.5.7).
pub const MAX_PIN_UTF8_BYTES: usize = 63;

// ---------------------------------------------------------------------------
// Base64url Binary Wrapper
// ---------------------------------------------------------------------------

/// Binary buffer serialized strictly as unpadded base64url per W3C WebAuthn Level 3
/// (`Base64URLString`).
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Base64UrlBytes(Vec<u8>);

impl Base64UrlBytes {
    /// Wrap raw bytes directly.
    #[must_use]
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    /// Decode a strict unpadded base64url string.
    pub fn from_base64url(encoded: &str) -> Result<Self, WebAuthnError> {
        if encoded.contains('=') || encoded.contains('+') || encoded.contains('/') {
            return Err(WebAuthnError::InvalidRequest {
                reason: "base64url field must use unpadded URL-safe encoding".to_owned(),
            });
        }
        URL_SAFE_NO_PAD
            .decode(encoded)
            .map(Self)
            .map_err(|err| WebAuthnError::InvalidRequest {
                reason: format!("invalid base64url bytes: {err}"),
            })
    }

    /// Encode bytes as an unpadded base64url string.
    #[must_use]
    pub fn to_base64url(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.0)
    }

    /// Borrow the underlying raw byte slice.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Consume into the underlying byte vector.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<Vec<u8>> for Base64UrlBytes {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl From<&[u8]> for Base64UrlBytes {
    fn from(bytes: &[u8]) -> Self {
        Self(bytes.to_vec())
    }
}

impl AsRef<[u8]> for Base64UrlBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Base64UrlBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Base64UrlBytes")
            .field(&self.to_base64url())
            .finish()
    }
}

impl Serialize for Base64UrlBytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_base64url())
    }
}

impl<'de> Deserialize<'de> for Base64UrlBytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_base64url(&raw).map_err(serde::de::Error::custom)
    }
}

// ---------------------------------------------------------------------------
// Sensitive PIN Wrapper (Zeroized on Drop + Redacted Debug/Display)
// ---------------------------------------------------------------------------

/// User-entered CTAP2 ClientPIN wrapped in [`Zeroizing`] with redacted formatting.
///
/// Neither `Debug` nor `Display` will ever emit the underlying PIN characters.
#[derive(Clone, PartialEq, Eq)]
pub struct SensitivePin(Zeroizing<String>);

impl SensitivePin {
    /// Wrap a raw PIN string entered in the GPUI Passkey Modal.
    #[must_use]
    pub fn new(pin: impl Into<String>) -> Self {
        Self(Zeroizing::new(pin.into()))
    }

    /// Access the raw PIN string exclusively for CTAP2 authentication.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        self.0.as_str()
    }

    /// Length in Unicode scalar values (CTAP2 measures `minPinLength` in code points).
    #[must_use]
    pub fn char_len(&self) -> usize {
        self.0.chars().count()
    }

    /// Length in UTF-8 bytes (CTAP2 caps ClientPIN at 63 UTF-8 bytes).
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.0.len()
    }

    /// Constant-time comparison against an expected PIN string (used by mock transports/tests).
    #[must_use]
    pub fn constant_time_eq(&self, expected: &str) -> bool {
        let a = self.0.as_bytes();
        let b = expected.as_bytes();
        let max_len = a.len().max(b.len());
        let mut diff = (a.len() ^ b.len()) as u8;
        for i in 0..max_len {
            let x = a.get(i).copied().unwrap_or(0);
            let y = b.get(i).copied().unwrap_or(0);
            diff |= x ^ y;
        }
        diff == 0
    }
}

impl fmt::Debug for SensitivePin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SensitivePin([REDACTED])")
    }
}

impl fmt::Display for SensitivePin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

// ---------------------------------------------------------------------------
// W3C WebAuthn Level 3 Request Types
// ---------------------------------------------------------------------------

/// Top-level parsed WebAuthn ceremony request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "publicKey", rename_all = "snake_case")]
pub enum WebAuthnRequest {
    Create(PublicKeyCreationOptions),
    Get(PublicKeyRequestOptions),
}

impl WebAuthnRequest {
    /// Parse a W3C `PublicKeyCredentialCreationOptionsJSON` document into `WebAuthnRequest::Create`.
    pub fn from_create_json(json: &str) -> Result<Self, WebAuthnError> {
        let opts: PublicKeyCreationOptions =
            serde_json::from_str(json).map_err(|err| WebAuthnError::InvalidRequest {
                reason: format!("invalid PublicKeyCredentialCreationOptionsJSON: {err}"),
            })?;
        opts.validate()?;
        Ok(Self::Create(opts))
    }

    /// Parse a W3C `PublicKeyCredentialRequestOptionsJSON` document into `WebAuthnRequest::Get`.
    pub fn from_get_json(json: &str) -> Result<Self, WebAuthnError> {
        let opts: PublicKeyRequestOptions =
            serde_json::from_str(json).map_err(|err| WebAuthnError::InvalidRequest {
                reason: format!("invalid PublicKeyCredentialRequestOptionsJSON: {err}"),
            })?;
        opts.validate()?;
        Ok(Self::Get(opts))
    }

    /// Parse a tagged `{ "kind": "create" | "get", "publicKey": { ... } }` envelope.
    pub fn from_envelope_json(json: &str) -> Result<Self, WebAuthnError> {
        let req: Self =
            serde_json::from_str(json).map_err(|err| WebAuthnError::InvalidRequest {
                reason: format!("invalid WebAuthn request envelope: {err}"),
            })?;
        req.validate()?;
        Ok(req)
    }

    /// Validate structural invariants required by W3C WebAuthn Level 3.
    pub fn validate(&self) -> Result<(), WebAuthnError> {
        match self {
            Self::Create(opts) => opts.validate(),
            Self::Get(opts) => opts.validate(),
        }
    }

    /// Return the page-requested `rpId` (before trusted browser validation), if present.
    #[must_use]
    pub fn requested_rp_id(&self) -> Option<&str> {
        match self {
            Self::Create(opts) => opts.rp.id.as_deref(),
            Self::Get(opts) => opts.rp_id.as_deref(),
        }
    }

    /// Return the raw challenge bytes.
    #[must_use]
    pub fn challenge(&self) -> &[u8] {
        match self {
            Self::Create(opts) => opts.challenge.as_bytes(),
            Self::Get(opts) => opts.challenge.as_bytes(),
        }
    }

    /// Return the normalized timeout bounded to `[MIN_TIMEOUT_MS, MAX_TIMEOUT_MS]`.
    #[must_use]
    pub fn effective_timeout_ms(&self) -> u64 {
        let raw = match self {
            Self::Create(opts) => opts.timeout,
            Self::Get(opts) => opts.timeout,
        };
        raw.unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
    }

    /// Whether this request is a registration (`create`) ceremony.
    #[must_use]
    pub const fn is_create(&self) -> bool {
        matches!(self, Self::Create(_))
    }
}

/// Alias matching the W3C WebAuthn Level 3 JSON serialization dictionary name.
pub type PublicKeyCredentialCreationOptionsJSON = PublicKeyCreationOptions;

/// Alias matching the W3C WebAuthn Level 3 JSON serialization dictionary name.
pub type PublicKeyCredentialRequestOptionsJSON = PublicKeyRequestOptions;

/// W3C WebAuthn Level 3 `PublicKeyCredentialCreationOptionsJSON`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicKeyCreationOptions {
    pub rp: RelyingPartyEntity,
    pub user: UserEntity,
    pub challenge: Base64UrlBytes,
    pub pub_key_cred_params: Vec<PubKeyCredParam>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_credentials: Vec<CredentialDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticator_selection: Option<AuthenticatorSelectionCriteria>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<PublicKeyCredentialHint>,
    #[serde(default)]
    pub attestation: AttestationConveyancePreference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<AuthenticationExtensionsClientInputs>,
}

impl PublicKeyCreationOptions {
    /// Validate required registration fields per W3C WebAuthn Level 3 §5.4.
    pub fn validate(&self) -> Result<(), WebAuthnError> {
        if self.challenge.is_empty() {
            return Err(WebAuthnError::InvalidRequest {
                reason: "challenge must not be empty".to_owned(),
            });
        }
        if self.rp.name.trim().is_empty() {
            return Err(WebAuthnError::InvalidRequest {
                reason: "rp.name must not be empty".to_owned(),
            });
        }
        if self.user.id.is_empty() || self.user.id.len() > 64 {
            return Err(WebAuthnError::InvalidRequest {
                reason: format!(
                    "user.id must be 1..=64 bytes per W3C WebAuthn (got {} bytes)",
                    self.user.id.len()
                ),
            });
        }
        if self.user.name.is_empty() {
            return Err(WebAuthnError::InvalidRequest {
                reason: "user.name must not be empty".to_owned(),
            });
        }
        if self.pub_key_cred_params.is_empty() {
            return Err(WebAuthnError::NotSupported {
                reason: "pubKeyCredParams must specify at least one credential parameter"
                    .to_owned(),
            });
        }
        if !self
            .pub_key_cred_params
            .iter()
            .any(|p| p.cred_type == "public-key")
        {
            return Err(WebAuthnError::NotSupported {
                reason: "pubKeyCredParams contains no 'public-key' entries".to_owned(),
            });
        }
        Ok(())
    }
}

/// W3C WebAuthn Level 3 `PublicKeyCredentialRequestOptionsJSON`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicKeyRequestOptions {
    pub challenge: Base64UrlBytes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rp_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_credentials: Vec<CredentialDescriptor>,
    #[serde(default)]
    pub user_verification: UserVerificationRequirement,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<PublicKeyCredentialHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<AuthenticationExtensionsClientInputs>,
}

impl PublicKeyRequestOptions {
    /// Validate required assertion fields per W3C WebAuthn Level 3 §5.5.
    pub fn validate(&self) -> Result<(), WebAuthnError> {
        if self.challenge.is_empty() {
            return Err(WebAuthnError::InvalidRequest {
                reason: "challenge must not be empty".to_owned(),
            });
        }
        Ok(())
    }
}

/// W3C `PublicKeyCredentialRpEntity`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelyingPartyEntity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
}

/// W3C `PublicKeyCredentialUserEntityJSON`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserEntity {
    pub id: Base64UrlBytes,
    pub name: String,
    pub display_name: String,
}

/// W3C `PublicKeyCredentialParameters`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PubKeyCredParam {
    #[serde(rename = "type")]
    pub cred_type: String,
    /// COSE algorithm identifier (e.g. `-7` for ES256, `-8` for EdDSA, `-257` for RS256).
    pub alg: i32,
}

/// W3C `PublicKeyCredentialDescriptorJSON`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialDescriptor {
    #[serde(rename = "type")]
    pub cred_type: String,
    pub id: Base64UrlBytes,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transports: Vec<AuthenticatorTransportKind>,
}

/// W3C `AuthenticatorTransport` values (with forward-compatible unknown variant).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthenticatorTransportKind {
    Usb,
    Nfc,
    Ble,
    SmartCard,
    Hybrid,
    Internal,
    #[serde(untagged)]
    Other(String),
}

/// W3C `AuthenticatorSelectionCriteria`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticatorSelectionCriteria {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticator_attachment: Option<AuthenticatorAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident_key: Option<ResidentKeyRequirement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_resident_key: Option<bool>,
    #[serde(default)]
    pub user_verification: UserVerificationRequirement,
}

/// W3C `AuthenticatorAttachment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthenticatorAttachment {
    Platform,
    CrossPlatform,
}

/// W3C `ResidentKeyRequirement`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResidentKeyRequirement {
    Discouraged,
    Preferred,
    Required,
}

/// W3C `UserVerificationRequirement`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserVerificationRequirement {
    Required,
    #[default]
    Preferred,
    Discouraged,
}

/// W3C `AttestationConveyancePreference`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttestationConveyancePreference {
    #[default]
    None,
    Indirect,
    Direct,
    Enterprise,
}

/// W3C Level 3 `PublicKeyCredentialHint`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PublicKeyCredentialHint {
    SecurityKey,
    ClientDevice,
    Hybrid,
    #[serde(untagged)]
    Other(String),
}

/// W3C `AuthenticationExtensionsClientInputs` (typed common fields + passthrough map).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationExtensionsClientInputs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cred_props: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_pin_length: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hmac_create_secret: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// W3C `AuthenticationExtensionsClientOutputs`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticationExtensionsClientOutputs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appid: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cred_props: Option<CredentialPropertiesOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hmac_create_secret: Option<bool>,
}

/// W3C `CredentialPropertiesOutput` (`rk` discoverable credential flag).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialPropertiesOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rk: Option<bool>,
}

// ---------------------------------------------------------------------------
// Resident-Key Discoverable Account (Account Chooser)
// ---------------------------------------------------------------------------

/// Discoverable (resident) passkey account offered in the GPUI Account Chooser.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoverableAccount {
    pub credential_id: Base64UrlBytes,
    pub user_id: Base64UrlBytes,
    pub user_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub rp_id: String,
}

// ---------------------------------------------------------------------------
// W3C WebAuthn Level 3 Response Types
// ---------------------------------------------------------------------------

/// Completed WebAuthn credential response serialized back to the JS bridge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "credential", rename_all = "snake_case")]
pub enum WebAuthnResponse {
    Registration(RegistrationResponse),
    Assertion(AssertionResponse),
}

/// W3C Level 3 `RegistrationResponseJSON`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrationResponse {
    pub id: String,
    pub raw_id: Base64UrlBytes,
    #[serde(rename = "type")]
    pub cred_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticator_attachment: Option<AuthenticatorAttachment>,
    pub response: AuthenticatorAttestationResponse,
    #[serde(default)]
    pub client_extension_results: AuthenticationExtensionsClientOutputs,
}

/// W3C Level 3 `AuthenticatorAttestationResponseJSON`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticatorAttestationResponse {
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: Base64UrlBytes,
    pub attestation_object: Base64UrlBytes,
    #[serde(default)]
    pub transports: Vec<AuthenticatorTransportKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticator_data: Option<Base64UrlBytes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<Base64UrlBytes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key_algorithm: Option<i32>,
}

/// W3C Level 3 `AuthenticationResponseJSON`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssertionResponse {
    pub id: String,
    pub raw_id: Base64UrlBytes,
    #[serde(rename = "type")]
    pub cred_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authenticator_attachment: Option<AuthenticatorAttachment>,
    pub response: AuthenticatorAssertionResponse,
    #[serde(default)]
    pub client_extension_results: AuthenticationExtensionsClientOutputs,
}

/// W3C Level 3 `AuthenticatorAssertionResponseJSON`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticatorAssertionResponse {
    #[serde(rename = "clientDataJSON")]
    pub client_data_json: Base64UrlBytes,
    pub authenticator_data: Base64UrlBytes,
    pub signature: Base64UrlBytes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_handle: Option<Base64UrlBytes>,
}
