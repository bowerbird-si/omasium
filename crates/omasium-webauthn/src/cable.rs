//! FIDO CTAP 2.2 §11.4 Hybrid / caBLE v2 QR payload generator, CBOR codec,
//! base-10 chunk encoder (`FIDO:/...`), ephemeral P-256 key generation, and
//! HKDF-SHA256 session key derivation (`BWB-1691`, `docs/auth-extensions.md` §4.2).
//!
//! Security invariant: `QrSecret`, `CableEphemeralKeyPair`, `CableDerivedKeys`,
//! and `CableQrSession` redact all secret material in `Debug` and `Display`
//! implementations and zeroize secret buffers on drop.

use crate::error::WebAuthnError;
use crate::qr::{QrEccLevel, QrMatrix};
use ciborium::Value as CborValue;
use ring::agreement::{self, ECDH_P256, EphemeralPrivateKey, UnparsedPublicKey};
use ring::hkdf;
use ring::rand::SystemRandom;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

/// Required URI prefix for FIDO CTAP 2.2 §11.4.2 Hybrid QR codes.
pub const FIDO_QR_URI_PREFIX: &str = "FIDO:/";

/// FIDO-assigned caBLE v2 tunnel server domains (CTAP 2.2 §11.4.5).
pub const ASSIGNED_TUNNEL_SERVER_DOMAINS: &[&str] = &["cable.ua5v.com", "cable.auth.com"];

/// Number of assigned tunnel server domains encoded in CBOR key `2`.
pub const DEFAULT_ASSIGNED_TUNNEL_DOMAINS: u64 = ASSIGNED_TUNNEL_SERVER_DOMAINS.len() as u64;

/// Number of raw CBOR bytes encoded per full decimal chunk (CTAP 2.2 §11.4.2).
const CHUNK_BYTE_LEN: usize = 7;
/// Number of ASCII decimal digits per full 7-byte chunk (`ceil(56 * log10(2)) = 17`).
const CHUNK_DIGIT_LEN: usize = 17;
/// Exact decimal digit lengths for trailing partial chunks of `0..=6` bytes.
const PARTIAL_CHUNK_DIGITS: [usize; 7] = [0, 3, 5, 8, 10, 13, 15];

/// Resolve a FIDO-assigned tunnel server domain index (`0` -> `cable.ua5v.com`, `1` -> `cable.auth.com`).
#[must_use]
pub fn assigned_tunnel_server_domain(index: u16) -> Option<&'static str> {
    ASSIGNED_TUNNEL_SERVER_DOMAINS
        .get(usize::from(index))
        .copied()
}

/// Operation hint encoded in CTAP 2.2 QR CBOR key `5`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CableOperationHint {
    /// `authenticatorMakeCredential` (`"mc"`).
    MakeCredential,
    /// `authenticatorGetAssertion` (`"ga"`).
    GetAssertion,
}

impl CableOperationHint {
    /// Exact CTAP 2.2 §11.4.2 hint string (`"mc"` or `"ga"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MakeCredential => "mc",
            Self::GetAssertion => "ga",
        }
    }

    /// Parse `"mc"` or `"ga"` back into [`CableOperationHint`].
    pub fn from_hint_str(raw: &str) -> Result<Self, WebAuthnError> {
        match raw {
            "mc" => Ok(Self::MakeCredential),
            "ga" => Ok(Self::GetAssertion),
            other => Err(WebAuthnError::Cable {
                reason: format!(
                    "unsupported caBLE operation hint '{other}' (expected 'mc' or 'ga')"
                ),
            }),
        }
    }
}

/// 16-byte cryptographic QR secret shared between desktop and phone via the QR code.
///
/// Automatically zeroized on drop and strictly redacted in `Debug` and `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct QrSecret(Zeroizing<[u8; 16]>);

impl QrSecret {
    /// Generate a fresh 16-byte cryptographically random QR secret via OS CSPRNG.
    pub fn generate() -> Result<Self, WebAuthnError> {
        let mut raw = Zeroizing::new([0u8; 16]);
        getrandom::fill(&mut *raw).map_err(|err| WebAuthnError::Crypto {
            reason: format!("failed to generate caBLE QR secret: {err}"),
        })?;
        Ok(Self(raw))
    }

    /// Construct from explicit 16 bytes (used by CBOR decoding and deterministic tests).
    #[must_use]
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Access the raw 16-byte secret exclusively for CBOR serialization or HKDF derivation.
    #[must_use]
    pub fn expose_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Debug for QrSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("QrSecret([REDACTED])")
    }
}

impl fmt::Display for QrSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Real NIST P-256 (secp256r1) ephemeral ECDH keypair generated via `ring`.
///
/// The private key is kept inside `ring::agreement::EphemeralPrivateKey`, never
/// exposed in logs, and zeroized on drop.
pub struct CableEphemeralKeyPair {
    private_key: Option<EphemeralPrivateKey>,
    compressed_public_key: [u8; 33],
}

impl CableEphemeralKeyPair {
    /// Generate a fresh P-256 ephemeral keypair and compute its 33-byte SEC1 compressed public key.
    pub fn generate() -> Result<Self, WebAuthnError> {
        let rng = SystemRandom::new();
        let private_key =
            EphemeralPrivateKey::generate(&ECDH_P256, &rng).map_err(|_| WebAuthnError::Crypto {
                reason: "failed to generate ephemeral P-256 keypair".to_owned(),
            })?;
        let public_key = private_key
            .compute_public_key()
            .map_err(|_| WebAuthnError::Crypto {
                reason: "failed to derive P-256 public key".to_owned(),
            })?;
        let compressed_public_key = compress_p256_uncompressed(public_key.as_ref())?;
        Ok(Self {
            private_key: Some(private_key),
            compressed_public_key,
        })
    }

    /// Return the 33-byte SEC1 compressed P-256 public key (`0x02`/`0x03 || X`).
    #[must_use]
    pub const fn compressed_public_key(&self) -> &[u8; 33] {
        &self.compressed_public_key
    }

    /// Perform single-use ECDH-P256 key agreement against a peer's 65-byte uncompressed public key.
    pub fn agree_shared_secret(
        mut self,
        peer_uncompressed_pubkey: &[u8],
    ) -> Result<Zeroizing<[u8; 32]>, WebAuthnError> {
        let priv_key = self
            .private_key
            .take()
            .ok_or_else(|| WebAuthnError::Crypto {
                reason: "ephemeral P-256 private key already consumed".to_owned(),
            })?;
        let peer = UnparsedPublicKey::new(&ECDH_P256, peer_uncompressed_pubkey);
        agreement::agree_ephemeral(priv_key, &peer, |shared| {
            let mut out = Zeroizing::new([0u8; 32]);
            if shared.len() != 32 {
                return Err(WebAuthnError::Crypto {
                    reason: format!("unexpected P-256 shared secret length {}", shared.len()),
                });
            }
            out.copy_from_slice(shared);
            Ok(out)
        })
        .map_err(|_| WebAuthnError::Crypto {
            reason: "P-256 ECDH key agreement failed".to_owned(),
        })?
    }
}

impl fmt::Debug for CableEphemeralKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CableEphemeralKeyPair")
            .field(
                "public_key_prefix",
                &format_args!("0x{:02x}", self.compressed_public_key[0]),
            )
            .field("public_key_len", &self.compressed_public_key.len())
            .field("private_key", &"[REDACTED]")
            .finish()
    }
}

/// Compress a 65-byte SEC1 uncompressed P-256 point (`0x04 || X || Y`) into its
/// 33-byte SEC1 compressed representation (`0x02 | (Y[31] & 1) || X`).
pub fn compress_p256_uncompressed(uncompressed: &[u8]) -> Result<[u8; 33], WebAuthnError> {
    if uncompressed.len() != 65 || uncompressed[0] != 0x04 {
        return Err(WebAuthnError::Crypto {
            reason: format!(
                "expected 65-byte uncompressed SEC1 P-256 point starting with 0x04 (got len={})",
                uncompressed.len()
            ),
        });
    }
    let mut compressed = [0u8; 33];
    compressed[0] = if (uncompressed[64] & 1) == 0 {
        0x02
    } else {
        0x03
    };
    compressed[1..33].copy_from_slice(&uncompressed[1..33]);
    Ok(compressed)
}

/// HKDF-SHA256 derived caBLE v2 session keys (CTAP 2.2 §11.4.3).
///
/// Zeroized on drop and strictly redacted in `Debug`.
pub struct CableDerivedKeys {
    eid_key: Zeroizing<[u8; 64]>,
    tunnel_id: Zeroizing<[u8; 16]>,
    psk: Zeroizing<[u8; 32]>,
}

impl CableDerivedKeys {
    /// Derive `EIDKey` (64 B), `TunnelID` (16 B), and `PSK` (32 B) from `qr_secret`
    /// using HKDF-SHA256 per CTAP 2.2 §11.4.3.
    pub fn derive_from_qr_secret(secret: &QrSecret) -> Result<Self, WebAuthnError> {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, &[]);
        let prk = salt.extract(secret.expose_bytes());

        let mut eid_key = Zeroizing::new([0u8; 64]);
        derive_purpose(&prk, 1, &mut *eid_key)?;

        let mut tunnel_id = Zeroizing::new([0u8; 16]);
        derive_purpose(&prk, 2, &mut *tunnel_id)?;

        let mut psk = Zeroizing::new([0u8; 32]);
        derive_purpose(&prk, 3, &mut *psk)?;

        Ok(Self {
            eid_key,
            tunnel_id,
            psk,
        })
    }

    #[must_use]
    pub fn eid_key(&self) -> &[u8; 64] {
        &self.eid_key
    }

    #[must_use]
    pub fn tunnel_id(&self) -> &[u8; 16] {
        &self.tunnel_id
    }

    #[must_use]
    pub fn psk(&self) -> &[u8; 32] {
        &self.psk
    }
}

impl fmt::Debug for CableDerivedKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CableDerivedKeys")
            .field("eid_key", &"[REDACTED]")
            .field("tunnel_id", &"[REDACTED]")
            .field("psk", &"[REDACTED]")
            .finish()
    }
}

struct HkdfOutputLen(usize);

impl hkdf::KeyType for HkdfOutputLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn derive_purpose(prk: &hkdf::Prk, purpose: u32, out: &mut [u8]) -> Result<(), WebAuthnError> {
    let info_bytes = purpose.to_le_bytes();
    let info = [&info_bytes[..]];
    let okm = prk
        .expand(&info, HkdfOutputLen(out.len()))
        .map_err(|_| WebAuthnError::Crypto {
            reason: format!("HKDF-SHA256 expand failed for caBLE purpose {purpose}"),
        })?;
    okm.fill(out).map_err(|_| WebAuthnError::Crypto {
        reason: format!("HKDF-SHA256 fill failed for caBLE purpose {purpose}"),
    })
}

/// Spec-compliant FIDO CTAP 2.2 §11.4.2 Hybrid / caBLE v2 QR payload.
#[derive(Clone, PartialEq, Eq)]
pub struct CableQrPayload {
    /// Key `0`: 33-byte compressed NIST P-256 public key (`0x02`/`0x03 || X`).
    pub public_key: [u8; 33],
    /// Key `1`: 16-byte cryptographic QR secret (redacted in `Debug`).
    pub qr_secret: QrSecret,
    /// Key `2`: number of assigned tunnel server domains known to the client (default `2`).
    pub assigned_tunnel_server_domains: u64,
    /// Key `3`: Unix timestamp in seconds when the QR payload was minted.
    pub current_time_unix_secs: Option<u64>,
    /// Key `4`: whether the client supports state-assisted (linking) transactions.
    pub supports_linking: bool,
    /// Key `5`: CTAP 2.2 operation hint (`"mc"` for create, `"ga"` for get).
    pub operation_hint: CableOperationHint,
}

impl CableQrPayload {
    /// Serialize into canonical CTAP 2.2 integer-keyed CBOR bytes (keys `0..=5` in ascending order).
    pub fn to_cbor_bytes(&self) -> Result<Vec<u8>, WebAuthnError> {
        validate_compressed_p256(&self.public_key)?;

        let mut entries: Vec<(CborValue, CborValue)> = Vec::with_capacity(6);
        entries.push((
            CborValue::Integer(0.into()),
            CborValue::Bytes(self.public_key.to_vec()),
        ));
        entries.push((
            CborValue::Integer(1.into()),
            CborValue::Bytes(self.qr_secret.expose_bytes().to_vec()),
        ));
        entries.push((
            CborValue::Integer(2.into()),
            CborValue::Integer(self.assigned_tunnel_server_domains.into()),
        ));
        if let Some(ts) = self.current_time_unix_secs {
            entries.push((CborValue::Integer(3.into()), CborValue::Integer(ts.into())));
        }
        entries.push((
            CborValue::Integer(4.into()),
            CborValue::Bool(self.supports_linking),
        ));
        entries.push((
            CborValue::Integer(5.into()),
            CborValue::Text(self.operation_hint.as_str().to_owned()),
        ));

        let mut out = Vec::with_capacity(96);
        ciborium::into_writer(&CborValue::Map(entries), &mut out).map_err(|err| {
            WebAuthnError::Cable {
                reason: format!("failed to encode caBLE CBOR payload: {err}"),
            }
        })?;
        Ok(out)
    }

    /// Decode a CTAP 2.2 integer-keyed CBOR payload back into [`CableQrPayload`].
    pub fn from_cbor_bytes(bytes: &[u8]) -> Result<Self, WebAuthnError> {
        let value: CborValue =
            ciborium::from_reader(bytes).map_err(|err| WebAuthnError::Cable {
                reason: format!("invalid caBLE CBOR payload: {err}"),
            })?;
        let CborValue::Map(entries) = value else {
            return Err(WebAuthnError::Cable {
                reason: "caBLE QR CBOR payload must be a map".to_owned(),
            });
        };

        let mut public_key: Option<[u8; 33]> = None;
        let mut qr_secret: Option<QrSecret> = None;
        let mut assigned_tunnel_server_domains: Option<u64> = None;
        let mut current_time_unix_secs: Option<u64> = None;
        let mut supports_linking = false;
        let mut operation_hint: Option<CableOperationHint> = None;

        for (k, v) in entries {
            let CborValue::Integer(ki) = k else {
                continue;
            };
            let key_i128: i128 = ki.into();
            match key_i128 {
                0 => {
                    let CborValue::Bytes(b) = v else {
                        return Err(WebAuthnError::Cable {
                            reason: "caBLE CBOR key 0 (public key) must be bytes".to_owned(),
                        });
                    };
                    let pk: [u8; 33] = b.try_into().map_err(|_| WebAuthnError::Cable {
                        reason: "caBLE CBOR key 0 (public key) must be exactly 33 bytes".to_owned(),
                    })?;
                    validate_compressed_p256(&pk)?;
                    public_key = Some(pk);
                }
                1 => {
                    let CborValue::Bytes(b) = v else {
                        return Err(WebAuthnError::Cable {
                            reason: "caBLE CBOR key 1 (qr secret) must be bytes".to_owned(),
                        });
                    };
                    let sec: [u8; 16] = b.try_into().map_err(|_| WebAuthnError::Cable {
                        reason: "caBLE CBOR key 1 (qr secret) must be exactly 16 bytes".to_owned(),
                    })?;
                    qr_secret = Some(QrSecret::from_bytes(sec));
                }
                2 => {
                    let CborValue::Integer(n) = v else {
                        return Err(WebAuthnError::Cable {
                            reason: "caBLE CBOR key 2 (assigned domains) must be unsigned int"
                                .to_owned(),
                        });
                    };
                    let n_u64 = u64::try_from(i128::from(n)).map_err(|_| WebAuthnError::Cable {
                        reason: "caBLE CBOR key 2 (assigned domains) out of u64 range".to_owned(),
                    })?;
                    assigned_tunnel_server_domains = Some(n_u64);
                }
                3 => {
                    let CborValue::Integer(n) = v else {
                        return Err(WebAuthnError::Cable {
                            reason: "caBLE CBOR key 3 (timestamp) must be unsigned int".to_owned(),
                        });
                    };
                    let n_u64 = u64::try_from(i128::from(n)).map_err(|_| WebAuthnError::Cable {
                        reason: "caBLE CBOR key 3 (timestamp) out of u64 range".to_owned(),
                    })?;
                    current_time_unix_secs = Some(n_u64);
                }
                4 => {
                    let CborValue::Bool(b) = v else {
                        return Err(WebAuthnError::Cable {
                            reason: "caBLE CBOR key 4 (supports linking) must be bool".to_owned(),
                        });
                    };
                    supports_linking = b;
                }
                5 => {
                    let CborValue::Text(s) = v else {
                        return Err(WebAuthnError::Cable {
                            reason: "caBLE CBOR key 5 (operation hint) must be text".to_owned(),
                        });
                    };
                    operation_hint = Some(CableOperationHint::from_hint_str(&s)?);
                }
                _ => {
                    // Forward-compatible: ignore unknown CTAP 2.2+ optional keys.
                }
            }
        }

        Ok(Self {
            public_key: public_key.ok_or_else(|| WebAuthnError::Cable {
                reason: "missing caBLE CBOR key 0 (33-byte compressed P-256 public key)".to_owned(),
            })?,
            qr_secret: qr_secret.ok_or_else(|| WebAuthnError::Cable {
                reason: "missing caBLE CBOR key 1 (16-byte QR secret)".to_owned(),
            })?,
            assigned_tunnel_server_domains: assigned_tunnel_server_domains.ok_or_else(|| {
                WebAuthnError::Cable {
                    reason: "missing caBLE CBOR key 2 (assigned tunnel server domains)".to_owned(),
                }
            })?,
            current_time_unix_secs,
            supports_linking,
            operation_hint: operation_hint.ok_or_else(|| WebAuthnError::Cable {
                reason: "missing caBLE CBOR key 5 (operation hint)".to_owned(),
            })?,
        })
    }

    /// Encode this payload into a spec-compliant `FIDO:/<decimal>` URI.
    pub fn to_fido_uri(&self) -> Result<String, WebAuthnError> {
        encode_fido_qr_uri(self)
    }
}

impl fmt::Debug for CableQrPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CableQrPayload")
            .field(
                "public_key_prefix",
                &format_args!("0x{:02x}", self.public_key[0]),
            )
            .field("qr_secret", &self.qr_secret)
            .field(
                "assigned_tunnel_server_domains",
                &self.assigned_tunnel_server_domains,
            )
            .field("current_time_unix_secs", &self.current_time_unix_secs)
            .field("supports_linking", &self.supports_linking)
            .field("operation_hint", &self.operation_hint)
            .finish()
    }
}

/// Active Hybrid / caBLE v2 pairing session holding the freshly generated P-256
/// keypair, QR payload, derived HKDF keys, and encoded `FIDO:/...` URI.
pub struct CableQrSession {
    keypair: CableEphemeralKeyPair,
    payload: CableQrPayload,
    derived_keys: CableDerivedKeys,
    uri: Zeroizing<String>,
}

impl CableQrSession {
    /// Mint a new ephemeral caBLE v2 QR session for `operation_hint` using the
    /// current system Unix timestamp.
    pub fn generate(operation_hint: CableOperationHint) -> Result<Self, WebAuthnError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self::generate_at(operation_hint, now, false)
    }

    /// Mint a new ephemeral caBLE v2 QR session at an explicit Unix timestamp.
    pub fn generate_at(
        operation_hint: CableOperationHint,
        unix_timestamp_secs: u64,
        supports_linking: bool,
    ) -> Result<Self, WebAuthnError> {
        let keypair = CableEphemeralKeyPair::generate()?;
        let qr_secret = QrSecret::generate()?;
        let derived_keys = CableDerivedKeys::derive_from_qr_secret(&qr_secret)?;
        let payload = CableQrPayload {
            public_key: *keypair.compressed_public_key(),
            qr_secret,
            assigned_tunnel_server_domains: DEFAULT_ASSIGNED_TUNNEL_DOMAINS,
            current_time_unix_secs: Some(unix_timestamp_secs),
            supports_linking,
            operation_hint,
        };
        let uri = Zeroizing::new(encode_fido_qr_uri(&payload)?);
        Ok(Self {
            keypair,
            payload,
            derived_keys,
            uri,
        })
    }

    #[must_use]
    pub const fn payload(&self) -> &CableQrPayload {
        &self.payload
    }

    #[must_use]
    pub const fn keypair(&self) -> &CableEphemeralKeyPair {
        &self.keypair
    }

    #[must_use]
    pub const fn derived_keys(&self) -> &CableDerivedKeys {
        &self.derived_keys
    }

    /// Access the raw `FIDO:/<digits>` URI exclusively for QR rendering or protocol verification.
    #[must_use]
    pub fn expose_fido_uri(&self) -> &str {
        self.uri.as_str()
    }

    /// Render this session's `FIDO:/...` URI directly into a vector [`QrMatrix`].
    pub fn to_qr_matrix(&self) -> Result<QrMatrix, WebAuthnError> {
        QrMatrix::encode_fido_uri_with_ecc(self.uri.as_str(), QrEccLevel::Low)
    }
}

impl fmt::Debug for CableQrSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CableQrSession")
            .field("keypair", &self.keypair)
            .field("payload", &self.payload)
            .field("derived_keys", &self.derived_keys)
            .field("uri", &"FIDO:/[REDACTED]")
            .finish()
    }
}

/// Encode a [`CableQrPayload`] into a FIDO CTAP 2.2 §11.4.2 `FIDO:/<decimal>` URI.
pub fn encode_fido_qr_uri(payload: &CableQrPayload) -> Result<String, WebAuthnError> {
    let cbor = payload.to_cbor_bytes()?;
    let digits = encode_fido_decimal_chunks(&cbor);
    Ok(format!("{FIDO_QR_URI_PREFIX}{digits}"))
}

/// Decode and strictly validate a `FIDO:/<decimal>` URI back into [`CableQrPayload`].
pub fn decode_fido_qr_uri(uri: &str) -> Result<CableQrPayload, WebAuthnError> {
    let digits = uri
        .strip_prefix(FIDO_QR_URI_PREFIX)
        .ok_or_else(|| WebAuthnError::Cable {
            reason: "FIDO QR URI must start with 'FIDO:/'".to_owned(),
        })?;
    let cbor = decode_fido_decimal_chunks(digits)?;
    CableQrPayload::from_cbor_bytes(&cbor)
}

/// CTAP 2.2 §11.4.2 base-10 chunk encoder (7 little-endian bytes -> 17 zero-padded ASCII digits).
#[must_use]
pub fn encode_fido_decimal_chunks(bytes: &[u8]) -> String {
    let full_chunks = bytes.len() / CHUNK_BYTE_LEN;
    let rem = bytes.len() % CHUNK_BYTE_LEN;
    let total_digits = full_chunks * CHUNK_DIGIT_LEN + PARTIAL_CHUNK_DIGITS[rem];
    let mut out = String::with_capacity(total_digits);

    for chunk in bytes.chunks(CHUNK_BYTE_LEN) {
        let mut buf = [0u8; 8];
        buf[..chunk.len()].copy_from_slice(chunk);
        let value = u64::from_le_bytes(buf);
        let width = if chunk.len() == CHUNK_BYTE_LEN {
            CHUNK_DIGIT_LEN
        } else {
            PARTIAL_CHUNK_DIGITS[chunk.len()]
        };
        use std::fmt::Write as _;
        let _ = write!(out, "{value:0width$}");
    }

    out
}

/// CTAP 2.2 §11.4.2 base-10 chunk decoder back into raw CBOR bytes.
pub fn decode_fido_decimal_chunks(digits: &str) -> Result<Vec<u8>, WebAuthnError> {
    if digits.is_empty() {
        return Err(WebAuthnError::Cable {
            reason: "FIDO QR URI has no decimal payload digits".to_owned(),
        });
    }
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(WebAuthnError::Cable {
            reason: "FIDO QR URI payload must contain ASCII decimal digits only".to_owned(),
        });
    }

    let full_chunks = digits.len() / CHUNK_DIGIT_LEN;
    let rem_digits = digits.len() % CHUNK_DIGIT_LEN;
    let rem_bytes = PARTIAL_CHUNK_DIGITS
        .iter()
        .position(|&d| d == rem_digits)
        .ok_or_else(|| WebAuthnError::Cable {
            reason: format!("invalid FIDO decimal tail length {rem_digits}"),
        })?;

    let mut out = Vec::with_capacity(full_chunks * CHUNK_BYTE_LEN + rem_bytes);

    for idx in 0..full_chunks {
        let slice = &digits[idx * CHUNK_DIGIT_LEN..(idx + 1) * CHUNK_DIGIT_LEN];
        let val: u64 = slice.parse().map_err(|_| WebAuthnError::Cable {
            reason: "failed to parse 17-digit FIDO decimal chunk".to_owned(),
        })?;
        if val >= (1u64 << 56) {
            return Err(WebAuthnError::Cable {
                reason: "FIDO 17-digit decimal chunk exceeds 56-bit range".to_owned(),
            });
        }
        out.extend_from_slice(&val.to_le_bytes()[..CHUNK_BYTE_LEN]);
    }

    if rem_bytes > 0 {
        let tail = &digits[full_chunks * CHUNK_DIGIT_LEN..];
        let val: u64 = tail.parse().map_err(|_| WebAuthnError::Cable {
            reason: "failed to parse trailing FIDO decimal chunk".to_owned(),
        })?;
        let max_exclusive = 1u64 << (rem_bytes * 8);
        if val >= max_exclusive {
            return Err(WebAuthnError::Cable {
                reason: format!(
                    "trailing FIDO decimal chunk exceeds {}-bit range",
                    rem_bytes * 8
                ),
            });
        }
        out.extend_from_slice(&val.to_le_bytes()[..rem_bytes]);
    }

    Ok(out)
}

fn validate_compressed_p256(key: &[u8; 33]) -> Result<(), WebAuthnError> {
    if key[0] != 0x02 && key[0] != 0x03 {
        return Err(WebAuthnError::Cable {
            reason: format!(
                "compressed P-256 public key must start with 0x02 or 0x03 (got 0x{:02x})",
                key[0]
            ),
        });
    }
    if key[1..].iter().all(|&b| b == 0) {
        return Err(WebAuthnError::Cable {
            reason: "compressed P-256 public key X coordinate cannot be all zeros".to_owned(),
        });
    }
    Ok(())
}
