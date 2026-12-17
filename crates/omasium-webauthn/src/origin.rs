//! Trusted browser-process origin validation, W3C WebAuthn Level 3 `rpId`
//! Public Suffix List verification (via `addr` / `psl`), cross-origin
//! `Permissions-Policy` enforcement, and canonical `clientDataJSON` + SHA-256
//! hashing (`BWB-1691`, `docs/auth-extensions.md` §4.2).
//!
//! Security invariant: NEVER trust a page-supplied `origin` string. The origin
//! must always come from the browser process's committed frame URL
//! (`frame.url()`).

use crate::error::WebAuthnError;
use crate::types::WebAuthnRequest;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use url::{Host, Url};

/// Trusted browser-process frame metadata supplied by `omasium-cef` / GPUI.
///
/// Must NEVER be populated from untrusted page JavaScript (`window.location`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedFrameContext {
    /// Committed URL of the frame invoking `navigator.credentials.create/get`.
    pub frame_url: String,
    /// Committed URL of the top-level browsing context, if the caller is an `<iframe>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_level_url: Option<String>,
    /// Whether `Permissions-Policy: publickey-credentials-create` permits this frame.
    pub permissions_policy_create: bool,
    /// Whether `Permissions-Policy: publickey-credentials-get` permits this frame.
    pub permissions_policy_get: bool,
}

impl TrustedFrameContext {
    /// Construct a trusted top-level browser frame context.
    #[must_use]
    pub fn top_level(frame_url: impl Into<String>) -> Self {
        Self {
            frame_url: frame_url.into(),
            top_level_url: None,
            permissions_policy_create: true,
            permissions_policy_get: true,
        }
    }

    /// Construct a trusted `<iframe>` browser context with explicit `Permissions-Policy` grants.
    #[must_use]
    pub fn iframe(
        top_level_url: impl Into<String>,
        frame_url: impl Into<String>,
        permissions_policy_create: bool,
        permissions_policy_get: bool,
    ) -> Self {
        Self {
            frame_url: frame_url.into(),
            top_level_url: Some(top_level_url.into()),
            permissions_policy_create,
            permissions_policy_get,
        }
    }
}

/// Verified secure-context web origin computed strictly in the browser process.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ValidatedOrigin {
    /// Canonical serialized origin (`https://example.com`, `http://localhost:3000`, etc.).
    pub origin: String,
    /// Normalized lowercase scheme (`https` or `http` for loopback).
    pub scheme: String,
    /// Normalized lowercase host (bracketed for IPv6, e.g. `[::1]`).
    pub host: String,
    /// Effective port number.
    pub port: u16,
    /// Whether the calling frame is cross-origin relative to the top-level document.
    pub cross_origin: bool,
    /// Canonical top-level origin if `cross_origin` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_level_origin: Option<String>,
}

impl ValidatedOrigin {
    /// Whether the origin host is an IPv4 or IPv6 literal.
    #[must_use]
    pub fn is_ip_host(&self) -> bool {
        is_ip_literal(&self.host)
    }

    /// Whether the origin host is a loopback address (`localhost`, `127.0.0.1`, `[::1]`).
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        is_loopback_host(&self.host)
    }
}

/// Complete browser-verified origin & Relying Party binding for a ceremony.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedCeremonyOrigin {
    pub origin: ValidatedOrigin,
    /// Effective W3C Relying Party ID (explicit or defaulted to `origin.host`).
    pub rp_id: String,
    /// `SHA-256(rp_id.as_bytes())` used by CTAP2 authenticators.
    pub rp_id_hash: [u8; 32],
}

/// W3C `CollectedClientData.type` discriminator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientDataType {
    #[serde(rename = "webauthn.create")]
    Create,
    #[serde(rename = "webauthn.get")]
    Get,
}

impl ClientDataType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "webauthn.create",
            Self::Get => "webauthn.get",
        }
    }
}

/// W3C WebAuthn Level 3 `CollectedClientData` serialized into `clientDataJSON`.
///
/// Field ordering follows W3C WebAuthn §5.8.1.1 (`type`, `challenge`, `origin`,
/// `crossOrigin`, optional `topOrigin`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectedClientData {
    #[serde(rename = "type")]
    pub ty: ClientDataType,
    pub challenge: String,
    pub origin: String,
    #[serde(rename = "crossOrigin")]
    pub cross_origin: bool,
    #[serde(rename = "topOrigin", skip_serializing_if = "Option::is_none")]
    pub top_origin: Option<String>,
}

/// Canonical `clientDataJSON` bytes and their `SHA-256` digest (`clientDataHash`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltClientData {
    pub client_data: CollectedClientData,
    pub json_bytes: Vec<u8>,
    pub hash: [u8; 32],
}

impl BuiltClientData {
    /// Return the UTF-8 JSON string of `clientDataJSON`.
    #[must_use]
    pub fn as_json_str(&self) -> &str {
        std::str::from_utf8(&self.json_bytes).unwrap_or("")
    }
}

/// Parse and enforce W3C Secure Context rules on the trusted browser frame URL.
///
/// Permits:
/// - `https://` with any valid host
/// - `http://localhost`, `http://127.0.0.1`, `http://[::1]` (any port)
///
/// Rejects non-loopback `http://`, `file://`, `data:`, `javascript:`, opaque
/// origins, and malformed URLs.
pub fn validate_origin(
    frame_url: &str,
    top_level_url: Option<&str>,
) -> Result<ValidatedOrigin, WebAuthnError> {
    let (scheme, host, port, origin) = parse_canonical_http_origin(frame_url)?;

    let is_secure = scheme == "https" || (scheme == "http" && is_loopback_host(&host));
    if !is_secure {
        return Err(WebAuthnError::InsecureOrigin {
            origin,
            reason: "WebAuthn requires https:// or loopback http:// (localhost, 127.0.0.1, [::1])"
                .to_owned(),
        });
    }

    let (cross_origin, top_level_origin) = match top_level_url {
        Some(top_raw) => {
            let (top_scheme, top_host, top_port, top_origin) =
                parse_canonical_http_origin(top_raw)?;
            let is_cross = top_scheme != scheme || top_host != host || top_port != port;
            if is_cross {
                (true, Some(top_origin))
            } else {
                (false, None)
            }
        }
        None => (false, None),
    };

    Ok(ValidatedOrigin {
        origin,
        scheme,
        host,
        port,
        cross_origin,
        top_level_origin,
    })
}

/// Enforce exact W3C WebAuthn Level 3 `rpId` validation against a browser-verified
/// [`ValidatedOrigin`] using `addr` / `psl` (Public Suffix List).
///
/// Rules enforced:
/// 1. IP-address origins and IP-address `rpId` values (including bracketed IPv6 and
///    WHATWG integer/hex IP encodings) are strictly rejected as invalid domain RP IDs.
/// 2. Public suffixes (`com`, `co.uk`, `github.io`, etc.) are rejected via `psl`.
/// 3. `localhost` is permitted ONLY when the calling origin host is `localhost`.
/// 4. Otherwise, `rpId` MUST share the exact registrable domain (eTLD+1) of `origin.host`
///    and `origin.host` MUST equal `rpId` or end with `.{rpId}` on a label boundary.
pub fn validate_rp_id(
    origin: &ValidatedOrigin,
    requested_rp_id: Option<&str>,
) -> Result<String, WebAuthnError> {
    let origin_host = origin.host.as_str();

    // W3C WebAuthn §5.1.3/§5.1.4: effectiveDomain must be a valid domain (never an IP address).
    if is_ip_literal(origin_host) {
        return Err(WebAuthnError::InvalidRpId {
            rp_id: requested_rp_id.unwrap_or(origin_host).to_owned(),
            origin_host: origin_host.to_owned(),
            reason: "IP addresses are not valid WebAuthn Relying Party IDs".to_owned(),
        });
    }

    let rp_id = match requested_rp_id {
        Some(raw) => normalize_and_validate_rp_id_syntax(raw, origin_host)?,
        None => origin_host.to_owned(),
    };

    // Special-case `localhost` per RFC 6761 / W3C WebAuthn local development rules.
    if origin_host == "localhost" {
        if rp_id == "localhost" {
            return Ok(rp_id);
        }
        return Err(WebAuthnError::InvalidRpId {
            rp_id,
            origin_host: origin_host.to_owned(),
            reason: "localhost origin may only claim rpId 'localhost'".to_owned(),
        });
    }
    if rp_id == "localhost" {
        return Err(WebAuthnError::InvalidRpId {
            rp_id,
            origin_host: origin_host.to_owned(),
            reason: "non-localhost origin cannot claim rpId 'localhost'".to_owned(),
        });
    }

    // Parse both origin host and requested rpId against the full Public Suffix List (`addr`/`psl`).
    let rp_domain = addr::parse_domain_name(&rp_id).map_err(|_| WebAuthnError::InvalidRpId {
        rp_id: rp_id.clone(),
        origin_host: origin_host.to_owned(),
        reason: "rpId is not a valid DNS domain name".to_owned(),
    })?;

    // If `root()` is `None`, the domain IS a public suffix (e.g. `com`, `co.uk`, `github.io`)
    // or a bare single-label host without a registrable suffix.
    let Some(rp_root) = rp_domain.root() else {
        return Err(WebAuthnError::PublicSuffixRpId { rp_id });
    };

    let origin_domain =
        addr::parse_domain_name(origin_host).map_err(|_| WebAuthnError::InvalidRpId {
            rp_id: rp_id.clone(),
            origin_host: origin_host.to_owned(),
            reason: "origin host is not a valid DNS domain name".to_owned(),
        })?;

    let Some(origin_root) = origin_domain.root() else {
        return Err(WebAuthnError::PublicSuffixRpId {
            rp_id: origin_host.to_owned(),
        });
    };

    // Must share the exact same registrable domain (eTLD+1) AND match on a label boundary.
    if origin_root != rp_root {
        let reason = format!(
            "rpId registrable domain '{rp_root}' does not match origin registrable domain '{origin_root}'"
        );
        return Err(WebAuthnError::InvalidRpId {
            rp_id,
            origin_host: origin_host.to_owned(),
            reason,
        });
    }

    let is_exact_or_parent_suffix =
        origin_host == rp_id || origin_host.ends_with(&format!(".{rp_id}"));
    if !is_exact_or_parent_suffix {
        return Err(WebAuthnError::InvalidRpId {
            rp_id,
            origin_host: origin_host.to_owned(),
            reason: "rpId must equal the origin host or be a registrable parent domain suffix"
                .to_owned(),
        });
    }

    Ok(rp_id)
}

/// Validate a trusted browser frame + WebAuthn request end-to-end:
/// 1. Validates the request's structural fields.
/// 2. Enforces secure context on `frame.frame_url` (never trusting page JS).
/// 3. Enforces `Permissions-Policy` (especially for cross-origin `<iframe>` calls).
/// 4. Enforces W3C `rpId` suffix + PSL rules.
/// 5. Builds canonical `clientDataJSON` and `SHA-256(clientDataJSON)` + `SHA-256(rpId)`.
pub fn validate_frame_and_request(
    frame: &TrustedFrameContext,
    request: &WebAuthnRequest,
) -> Result<(VerifiedCeremonyOrigin, BuiltClientData), WebAuthnError> {
    request.validate()?;

    let origin = validate_origin(&frame.frame_url, frame.top_level_url.as_deref())?;

    // Enforce Permissions-Policy for create/get (critical for cross-origin iframes).
    let (client_data_type, op_name, policy_allowed) = match request {
        WebAuthnRequest::Create(_) => (
            ClientDataType::Create,
            "create",
            frame.permissions_policy_create,
        ),
        WebAuthnRequest::Get(_) => (ClientDataType::Get, "get", frame.permissions_policy_get),
    };

    if !policy_allowed {
        return Err(WebAuthnError::CrossOriginNotAllowed {
            operation: op_name,
            origin: origin.origin.clone(),
        });
    }

    let rp_id = validate_rp_id(&origin, request.requested_rp_id())?;
    let rp_id_hash = sha256_bytes(rp_id.as_bytes());
    let client_data = build_client_data(client_data_type, request.challenge(), &origin)?;

    Ok((
        VerifiedCeremonyOrigin {
            origin,
            rp_id,
            rp_id_hash,
        },
        client_data,
    ))
}

/// Build canonical W3C `clientDataJSON` bytes and `SHA-256(clientDataJSON)`.
pub fn build_client_data(
    ty: ClientDataType,
    challenge: &[u8],
    origin: &ValidatedOrigin,
) -> Result<BuiltClientData, WebAuthnError> {
    if challenge.is_empty() {
        return Err(WebAuthnError::InvalidRequest {
            reason: "challenge must not be empty".to_owned(),
        });
    }

    let client_data = CollectedClientData {
        ty,
        challenge: URL_SAFE_NO_PAD.encode(challenge),
        origin: origin.origin.clone(),
        cross_origin: origin.cross_origin,
        top_origin: if origin.cross_origin {
            origin.top_level_origin.clone()
        } else {
            None
        },
    };

    let json_bytes = serde_json::to_vec(&client_data).map_err(|err| WebAuthnError::Crypto {
        reason: format!("failed to serialize clientDataJSON: {err}"),
    })?;
    let hash = sha256_bytes(&json_bytes);

    Ok(BuiltClientData {
        client_data,
        json_bytes,
        hash,
    })
}

/// Compute `SHA-256(data)` as a fixed 32-byte array.
#[must_use]
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn parse_canonical_http_origin(raw: &str) -> Result<(String, String, u16, String), WebAuthnError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WebAuthnError::InvalidOrigin {
            raw: raw.to_owned(),
            reason: "origin URL cannot be empty".to_owned(),
        });
    }
    let parsed = Url::parse(trimmed).map_err(|err| WebAuthnError::InvalidOrigin {
        raw: trimmed.to_owned(),
        reason: err.to_string(),
    })?;

    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return Err(WebAuthnError::InsecureOrigin {
            origin: trimmed.to_owned(),
            reason: format!("scheme '{scheme}' is not a valid WebAuthn origin scheme"),
        });
    }

    let host = match parsed.host() {
        Some(Host::Domain(d)) => {
            let norm = d.trim_end_matches('.').to_ascii_lowercase();
            if norm.is_empty() {
                return Err(WebAuthnError::InvalidOrigin {
                    raw: trimmed.to_owned(),
                    reason: "origin host is empty".to_owned(),
                });
            }
            norm
        }
        Some(Host::Ipv4(ip)) => ip.to_string(),
        Some(Host::Ipv6(ip)) => format!("[{ip}]"),
        None => {
            return Err(WebAuthnError::InvalidOrigin {
                raw: trimmed.to_owned(),
                reason: "origin has no host".to_owned(),
            });
        }
    };

    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| WebAuthnError::InvalidOrigin {
            raw: trimmed.to_owned(),
            reason: "could not determine effective port".to_owned(),
        })?;

    let is_default_port = (scheme == "https" && port == 443) || (scheme == "http" && port == 80);
    let origin = if is_default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    };

    Ok((scheme, host, port, origin))
}

fn normalize_and_validate_rp_id_syntax(
    raw: &str,
    origin_host: &str,
) -> Result<String, WebAuthnError> {
    if raw.is_empty()
        || raw.chars().any(char::is_whitespace)
        || raw.contains("://")
        || raw.contains('/')
        || raw.contains(':')
        || raw.starts_with('.')
        || raw.ends_with('.')
        || raw.contains("..")
    {
        return Err(WebAuthnError::InvalidRpId {
            rp_id: raw.to_owned(),
            origin_host: origin_host.to_owned(),
            reason:
                "rpId must be a bare valid domain name without scheme, port, path, or empty labels"
                    .to_owned(),
        });
    }

    if is_ip_literal(raw) {
        return Err(WebAuthnError::InvalidRpId {
            rp_id: raw.to_owned(),
            origin_host: origin_host.to_owned(),
            reason: "IP addresses are not permitted as WebAuthn rpId".to_owned(),
        });
    }

    match Host::parse(raw) {
        Ok(Host::Domain(domain)) => {
            let norm = domain.to_ascii_lowercase();
            if norm.is_empty() || is_ip_literal(&norm) {
                return Err(WebAuthnError::InvalidRpId {
                    rp_id: raw.to_owned(),
                    origin_host: origin_host.to_owned(),
                    reason: "rpId resolved to an invalid or IP host".to_owned(),
                });
            }
            Ok(norm)
        }
        Ok(Host::Ipv4(_) | Host::Ipv6(_)) => Err(WebAuthnError::InvalidRpId {
            rp_id: raw.to_owned(),
            origin_host: origin_host.to_owned(),
            reason: "IP addresses are not permitted as WebAuthn rpId".to_owned(),
        }),
        Err(_) => Err(WebAuthnError::InvalidRpId {
            rp_id: raw.to_owned(),
            origin_host: origin_host.to_owned(),
            reason: "rpId failed WHATWG host parsing".to_owned(),
        }),
    }
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost" || host == "127.0.0.1" || host == "[::1]"
}

fn is_ip_literal(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<IpAddr>().is_ok()
}
