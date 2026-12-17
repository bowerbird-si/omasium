//! Pure-Rust CRX3 binary parser, cryptographic verifier, Chrome extension ID calculator,
//! and hardened atomic ZIP unpacker (`BWB-1673`, `docs/auth-extensions.md` §2.1).
//!
//! # CRX3 Container Format
//! - Bytes `0..4`: ASCII magic `"Cr24"`
//! - Bytes `4..8`: format version (`3u32`, little-endian)
//! - Bytes `8..12`: protobuf `CrxFileHeader` byte length (`u32`, little-endian)
//! - Bytes `12..12 + header_len`: protobuf `CrxFileHeader`
//!   - Field `2` (repeated length-delimited): `sha256_with_rsa` (`AsymmetricKeyProof`)
//!   - Field `3` (repeated length-delimited): `sha256_with_ecdsa` (`AsymmetricKeyProof`)
//!   - Field `4` (optional length-delimited): `verified_contents`
//!   - Field `10000` (optional length-delimited): `signed_header_data` (`SignedData`)
//!     - `SignedData` field `1` (length-delimited): 16-byte `crx_id`
//! - Bytes `12 + header_len..`: ZIP archive payload
//!
//! # Security Guarantees
//! - Verifies RSA-PKCS1-SHA256 (`2048..=8192`-bit) and ECDSA-P256-SHA256 ASN.1 proofs via `ring`
//!   over the canonical CRX3 signed payload `"CRX3 SignedData\0" || le32(len) || signed_header_data || zip`.
//! - Confirms at least one verified proof public key hashes (`SHA-256[0..16]`) to `SignedData.crx_id`.
//! - Rejects zip-slip (`..`), absolute paths, backslashes, NUL bytes, Windows drive prefixes,
//!   symlinks, duplicate/conflicting paths, encrypted entries, CRC-32 mismatches, zip bombs
//!   (bounded streaming decompression), and excessive file counts.
//! - Unpacks into a `0700` sibling staging directory and atomically renames into place, cleaning up
//!   the staging directory unconditionally on any failure.

use crate::error::ExtensionsError;
use base64::Engine as _;
use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use ring::signature::{ECDSA_P256_SHA256_ASN1, RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// CRX container magic bytes (`"Cr24"`).
pub const CRX3_MAGIC: &[u8; 4] = b"Cr24";

/// Supported CRX container format version.
pub const CRX3_VERSION: u32 = 3;

/// Fixed 16-byte domain separation prefix for CRX3 signatures (`"CRX3 SignedData\0"`).
pub const CRX3_SIGNED_DATA_PREFIX: &[u8] = b"CRX3 SignedData\x00";

/// Default maximum CRX3 protobuf header size (1 MiB).
pub const DEFAULT_MAX_HEADER_BYTES: usize = 1024 * 1024;

/// Default maximum total unpacked extension size (128 MiB).
pub const DEFAULT_MAX_UNPACKED_BYTES: u64 = 128 * 1024 * 1024;

/// Default maximum file/entry count inside an extension archive.
pub const DEFAULT_MAX_FILE_COUNT: usize = 4_096;

/// Default maximum relative directory nesting depth inside an extension archive.
pub const DEFAULT_MAX_PATH_DEPTH: usize = 32;

const ZIP_LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const ZIP_ZIP64_EOCD_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP_ZIP64_EOCD_SIG: u32 = 0x0606_4b50;

const ZIP_METHOD_STORED: u16 = 0;
const ZIP_METHOD_DEFLATED: u16 = 8;

const UNIX_FILE_TYPE_MASK: u32 = 0o170_000;
const UNIX_FILE_TYPE_DIR: u32 = 0o040_000;
const UNIX_FILE_TYPE_SYMLINK: u32 = 0o120_000;

/// OID `1.2.840.10045.2.1` (`id-ecPublicKey`).
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
/// OID `1.2.840.10045.3.1.7` (`prime256v1` / NIST P-256).
const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
/// OID `1.2.840.113549.1.1.1` (`rsaEncryption`).
const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

static STAGING_NONCE: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Chrome Extension ID helpers (`a..=p` nibble encoding)
// ---------------------------------------------------------------------------

/// Validate a 32-character Chrome extension ID (every byte in `b'a'..=b'p'`).
#[must_use]
pub fn is_valid_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// Validate an extension ID, returning [`ExtensionsError::InvalidExtensionId`] on failure.
pub fn validate_extension_id(id: &str) -> Result<(), ExtensionsError> {
    if is_valid_extension_id(id) {
        Ok(())
    } else {
        Err(ExtensionsError::InvalidExtensionId { id: id.to_owned() })
    }
}

/// Encode a 16-byte CRX ID into a deterministic 32-character Chrome extension ID (`a..=p`).
#[must_use]
pub fn crx_id_to_extension_id(crx_id: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for &byte in crx_id {
        out.push((b'a' + (byte >> 4)) as char);
        out.push((b'a' + (byte & 0x0f)) as char);
    }
    out
}

/// Decode a 32-character Chrome extension ID (`a..=p`) back to its 16-byte `crx_id`.
pub fn extension_id_to_crx_id(id: &str) -> Result<[u8; 16], ExtensionsError> {
    validate_extension_id(id)?;
    let bytes = id.as_bytes();
    let mut out = [0u8; 16];
    for (idx, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = chunk[0] - b'a';
        let lo = chunk[1] - b'a';
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

/// Derive the 16-byte CRX ID (`SHA-256(public_key_der)[0..16]`) from a DER SubjectPublicKeyInfo.
#[must_use]
pub fn crx_id_from_public_key(public_key_der: &[u8]) -> [u8; 16] {
    let digest = Sha256::digest(public_key_der);
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// Compute the deterministic 32-character Chrome extension ID from a DER SubjectPublicKeyInfo.
#[must_use]
pub fn extension_id_from_public_key(public_key_der: &[u8]) -> String {
    let crx_id = crx_id_from_public_key(public_key_der);
    crx_id_to_extension_id(&crx_id)
}

/// Compute the deterministic 32-character Chrome extension ID from a `manifest.json` base64 `"key"`.
pub fn extension_id_from_manifest_key(base64_key: &str) -> Result<String, ExtensionsError> {
    let compact: String = base64_key
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if compact.is_empty() {
        return Err(ExtensionsError::InvalidManifest {
            detail: "manifest `key` field is empty".to_owned(),
        });
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|err| ExtensionsError::InvalidManifest {
            detail: format!("invalid base64 in manifest `key`: {err}"),
        })?;
    Ok(extension_id_from_public_key(&der))
}

// ---------------------------------------------------------------------------
// CRX3 protobuf data model
// ---------------------------------------------------------------------------

/// One `AsymmetricKeyProof` entry from `CrxFileHeader`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AsymmetricKeyProof {
    /// SubjectPublicKeyInfo DER bytes (protobuf field 1).
    pub public_key: Vec<u8>,
    /// Signature bytes over the canonical CRX3 signed payload (protobuf field 2).
    pub signature: Vec<u8>,
}

/// Decoded `SignedData` protobuf inside `CrxFileHeader.signed_header_data`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedData {
    /// 16-byte binary CRX identifier (protobuf field 1).
    pub crx_id: [u8; 16],
}

/// Decoded `CrxFileHeader` protobuf message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrxFileHeader {
    /// Field 2: RSA PKCS#1 v1.5 + SHA-256 proofs.
    pub sha256_with_rsa: Vec<AsymmetricKeyProof>,
    /// Field 3: ECDSA P-256 + SHA-256 proofs.
    pub sha256_with_ecdsa: Vec<AsymmetricKeyProof>,
    /// Field 4: Optional verified contents blob.
    pub verified_contents: Option<Vec<u8>>,
    /// Field 10000: Raw serialized `SignedData` protobuf bytes.
    pub signed_header_data: Vec<u8>,
    /// Parsed `SignedData` extracted from `signed_header_data`.
    pub signed_data: SignedData,
}

/// Verification strictness mode for CRX3 parsing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Crx3VerifyMode {
    /// Verify RSA/ECDSA cryptographic signatures AND bind `crx_id` to a verified publisher key.
    #[default]
    StrictSignature,
    /// Validate container framing, protobuf structure, and `crx_id == SHA256(public_key)[..16]`
    /// without checking cryptographic signature bytes (for inspection of unsigned synthetic data).
    StructuralAndKeyBindingOnly,
}

/// Summary of verified cryptographic proofs on a CRX3 archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedProofSummary {
    pub rsa_proof_count: usize,
    pub ecdsa_proof_count: usize,
    pub signatures_verified: bool,
    pub publisher_key_sha256_hex: String,
}

/// Parsed and validated CRX3 archive borrowing the trailing ZIP payload slice.
#[derive(Clone, Debug)]
pub struct ParsedCrx3<'a> {
    pub extension_id: String,
    pub crx_id: [u8; 16],
    pub header_len: u32,
    pub header: CrxFileHeader,
    pub verification: VerifiedProofSummary,
    pub zip_payload: &'a [u8],
}

/// Resource limits and behavior flags for safe CRX3/ZIP unpacking.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpackLimits {
    /// Maximum allowed CRX3 protobuf header length in bytes.
    pub max_header_bytes: usize,
    /// Maximum total unpacked file payload bytes across the entire archive.
    pub max_unpacked_bytes: u64,
    /// Maximum number of entries (files + directories) in the ZIP central directory.
    pub max_file_count: usize,
    /// Maximum relative directory depth for any archive entry.
    pub max_path_depth: usize,
    /// Require `manifest.json` to exist as a regular file at archive root before atomic swap.
    pub require_manifest: bool,
    /// Atomically replace `target_dir` if it already exists (`true`) or fail with `TargetAlreadyExists`.
    pub replace_existing: bool,
}

impl Default for UnpackLimits {
    fn default() -> Self {
        Self {
            max_header_bytes: DEFAULT_MAX_HEADER_BYTES,
            max_unpacked_bytes: DEFAULT_MAX_UNPACKED_BYTES,
            max_file_count: DEFAULT_MAX_FILE_COUNT,
            max_path_depth: DEFAULT_MAX_PATH_DEPTH,
            require_manifest: true,
            replace_existing: true,
        }
    }
}

/// Result returned after verifying and atomically unpacking a CRX3 archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpackedCrx3 {
    pub extension_id: String,
    pub crx_id: [u8; 16],
    pub verification: VerifiedProofSummary,
    pub target_dir: PathBuf,
    pub file_count: usize,
    pub total_unpacked_bytes: u64,
}

/// Summary returned after safely unpacking a standalone ZIP buffer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpackSummary {
    pub target_dir: PathBuf,
    pub file_count: usize,
    pub dir_count: usize,
    pub total_unpacked_bytes: u64,
}

// ---------------------------------------------------------------------------
// CRX3 parser & cryptographic verifier
// ---------------------------------------------------------------------------

/// Parse and cryptographically verify a CRX3 binary buffer (`StrictSignature` mode).
pub fn parse_and_verify_crx3<'a>(
    bytes: &'a [u8],
    expected_extension_id: Option<&str>,
    max_header_bytes: usize,
) -> Result<ParsedCrx3<'a>, ExtensionsError> {
    parse_crx3_with_mode(
        bytes,
        expected_extension_id,
        max_header_bytes,
        Crx3VerifyMode::StrictSignature,
    )
}

/// Parse and verify a CRX3 binary buffer using the specified [`Crx3VerifyMode`].
pub fn parse_crx3_with_mode<'a>(
    bytes: &'a [u8],
    expected_extension_id: Option<&str>,
    max_header_bytes: usize,
    mode: Crx3VerifyMode,
) -> Result<ParsedCrx3<'a>, ExtensionsError> {
    if bytes.len() < 12 {
        return Err(ExtensionsError::TruncatedCrx {
            detail: format!(
                "CRX3 requires at least 12 header bytes, got {}",
                bytes.len()
            ),
        });
    }
    if &bytes[0..4] != CRX3_MAGIC {
        return Err(ExtensionsError::InvalidCrxMagic);
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != CRX3_VERSION {
        return Err(ExtensionsError::UnsupportedCrxVersion { version });
    }
    let header_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let header_len_usize = header_len as usize;
    if header_len_usize == 0 {
        return Err(ExtensionsError::TruncatedCrx {
            detail: "CRX3 protobuf header length is zero".to_owned(),
        });
    }
    if header_len_usize > max_header_bytes {
        return Err(ExtensionsError::TruncatedCrx {
            detail: format!(
                "CRX3 header length {header_len_usize} exceeds limit {max_header_bytes}"
            ),
        });
    }
    let header_end =
        12usize
            .checked_add(header_len_usize)
            .ok_or_else(|| ExtensionsError::TruncatedCrx {
                detail: "CRX3 header length overflow".to_owned(),
            })?;
    if header_end > bytes.len() {
        return Err(ExtensionsError::TruncatedCrx {
            detail: format!(
                "CRX3 header ends at byte {header_end}, but file is only {} bytes",
                bytes.len()
            ),
        });
    }

    let header_bytes = &bytes[12..header_end];
    let zip_payload = &bytes[header_end..];
    if zip_payload.is_empty() {
        return Err(ExtensionsError::TruncatedCrx {
            detail: "CRX3 contains no ZIP payload after header".to_owned(),
        });
    }

    let header = decode_crx_file_header(header_bytes)?;
    let crx_id = header.signed_data.crx_id;
    let extension_id = crx_id_to_extension_id(&crx_id);

    if let Some(expected) = expected_extension_id {
        validate_extension_id(expected)?;
        if extension_id != expected {
            return Err(ExtensionsError::ExpectedExtensionIdMismatch {
                expected: expected.to_owned(),
                actual: extension_id,
            });
        }
    }

    let verification = verify_header_proofs(&header, &crx_id, zip_payload, mode)?;

    Ok(ParsedCrx3 {
        extension_id,
        crx_id,
        header_len,
        header,
        verification,
        zip_payload,
    })
}

/// Parse, verify, and safely unpack a CRX3 binary archive atomically into `target_dir`.
pub fn unpack_crx3_bytes(
    bytes: &[u8],
    target_dir: &Path,
    expected_extension_id: Option<&str>,
    limits: &UnpackLimits,
) -> Result<UnpackedCrx3, ExtensionsError> {
    let parsed = parse_and_verify_crx3(bytes, expected_extension_id, limits.max_header_bytes)?;
    let summary = unpack_zip_safe(parsed.zip_payload, target_dir, limits)?;
    Ok(UnpackedCrx3 {
        extension_id: parsed.extension_id,
        crx_id: parsed.crx_id,
        verification: parsed.verification,
        target_dir: summary.target_dir,
        file_count: summary.file_count,
        total_unpacked_bytes: summary.total_unpacked_bytes,
    })
}

/// Read a CRX3 file from disk, verify its signature, and safely unpack it atomically into `target_dir`.
pub fn unpack_crx3_file(
    crx_path: &Path,
    target_dir: &Path,
    expected_extension_id: Option<&str>,
    limits: &UnpackLimits,
) -> Result<UnpackedCrx3, ExtensionsError> {
    let bytes = fs::read(crx_path).map_err(|err| ExtensionsError::io(crx_path, err))?;
    unpack_crx3_bytes(&bytes, target_dir, expected_extension_id, limits)
}

/// Construct the canonical CRX3 signed payload:
/// `"CRX3 SignedData\0" || le32(signed_header_data.len()) || signed_header_data || zip_payload`.
pub fn build_crx3_signed_message(
    signed_header_data: &[u8],
    zip_payload: &[u8],
) -> Result<Vec<u8>, ExtensionsError> {
    let header_len_u32 =
        u32::try_from(signed_header_data.len()).map_err(|_| ExtensionsError::TruncatedCrx {
            detail: "signed_header_data exceeds u32::MAX".to_owned(),
        })?;
    let total_len = CRX3_SIGNED_DATA_PREFIX
        .len()
        .checked_add(4)
        .and_then(|n| n.checked_add(signed_header_data.len()))
        .and_then(|n| n.checked_add(zip_payload.len()))
        .ok_or_else(|| ExtensionsError::TruncatedCrx {
            detail: "signed CRX3 message length overflow".to_owned(),
        })?;
    let mut msg = Vec::with_capacity(total_len);
    msg.extend_from_slice(CRX3_SIGNED_DATA_PREFIX);
    msg.extend_from_slice(&header_len_u32.to_le_bytes());
    msg.extend_from_slice(signed_header_data);
    msg.extend_from_slice(zip_payload);
    Ok(msg)
}

fn verify_header_proofs(
    header: &CrxFileHeader,
    crx_id: &[u8; 16],
    zip_payload: &[u8],
    mode: Crx3VerifyMode,
) -> Result<VerifiedProofSummary, ExtensionsError> {
    if header.sha256_with_rsa.is_empty() && header.sha256_with_ecdsa.is_empty() {
        return Err(ExtensionsError::NoAsymmetricProofs);
    }

    let signed_message = match mode {
        Crx3VerifyMode::StrictSignature => Some(build_crx3_signed_message(
            &header.signed_header_data,
            zip_payload,
        )?),
        Crx3VerifyMode::StructuralAndKeyBindingOnly => None,
    };

    let mut matched_publisher_sha256: Option<String> = None;

    for (idx, proof) in header.sha256_with_rsa.iter().enumerate() {
        if proof.public_key.is_empty() || proof.signature.is_empty() {
            return Err(ExtensionsError::SignatureVerificationFailed {
                detail: format!("RSA proof #{idx} has empty public_key or signature"),
            });
        }
        if let Some(msg) = signed_message.as_deref() {
            let rsa_pub_der = extract_rsa_public_key_from_spki(&proof.public_key)?;
            let verifier = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, rsa_pub_der);
            verifier.verify(msg, &proof.signature).map_err(|_| {
                ExtensionsError::SignatureVerificationFailed {
                    detail: format!("RSA-PKCS1-SHA256 proof #{idx} signature invalid"),
                }
            })?;
        }
        let digest = Sha256::digest(&proof.public_key);
        if &digest[..16] == crx_id {
            matched_publisher_sha256 = Some(hex_encode(&digest));
        }
    }

    for (idx, proof) in header.sha256_with_ecdsa.iter().enumerate() {
        if proof.public_key.is_empty() || proof.signature.is_empty() {
            return Err(ExtensionsError::SignatureVerificationFailed {
                detail: format!("ECDSA proof #{idx} has empty public_key or signature"),
            });
        }
        if let Some(msg) = signed_message.as_deref() {
            let ec_point = extract_ecdsa_p256_point_from_spki(&proof.public_key)?;
            let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, ec_point);
            verifier.verify(msg, &proof.signature).map_err(|_| {
                ExtensionsError::SignatureVerificationFailed {
                    detail: format!("ECDSA-P256-SHA256 proof #{idx} signature invalid"),
                }
            })?;
        }
        let digest = Sha256::digest(&proof.public_key);
        if &digest[..16] == crx_id {
            matched_publisher_sha256 = Some(hex_encode(&digest));
        }
    }

    let Some(publisher_key_sha256_hex) = matched_publisher_sha256 else {
        return Err(ExtensionsError::CrxIdProofMismatch);
    };

    Ok(VerifiedProofSummary {
        rsa_proof_count: header.sha256_with_rsa.len(),
        ecdsa_proof_count: header.sha256_with_ecdsa.len(),
        signatures_verified: mode == Crx3VerifyMode::StrictSignature,
        publisher_key_sha256_hex,
    })
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

// ---------------------------------------------------------------------------
// Pure-Rust minimal protobuf decoder for `crx3.proto`
// ---------------------------------------------------------------------------

struct ProtoReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    const fn is_eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn read_varint(&mut self) -> Result<u64, ExtensionsError> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        for _ in 0..10 {
            let byte = *self
                .buf
                .get(self.pos)
                .ok_or_else(|| ExtensionsError::InvalidProtobuf {
                    detail: "unexpected EOF while reading varint".to_owned(),
                })?;
            self.pos += 1;
            let low = u64::from(byte & 0x7f);
            if shift == 63 && low > 1 {
                return Err(ExtensionsError::InvalidProtobuf {
                    detail: "varint overflows u64".to_owned(),
                });
            }
            result |= low << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(ExtensionsError::InvalidProtobuf {
            detail: "varint exceeds 10 bytes".to_owned(),
        })
    }

    fn read_tag(&mut self) -> Result<(u32, u8), ExtensionsError> {
        let tag = self.read_varint()?;
        let wire_type = (tag & 0x07) as u8;
        let field_number =
            u32::try_from(tag >> 3).map_err(|_| ExtensionsError::InvalidProtobuf {
                detail: "protobuf field number exceeds u32".to_owned(),
            })?;
        if field_number == 0 {
            return Err(ExtensionsError::InvalidProtobuf {
                detail: "protobuf field number 0 is invalid".to_owned(),
            });
        }
        Ok((field_number, wire_type))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8], ExtensionsError> {
        let len_u64 = self.read_varint()?;
        let len = usize::try_from(len_u64).map_err(|_| ExtensionsError::InvalidProtobuf {
            detail: "length-delimited field exceeds usize".to_owned(),
        })?;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| ExtensionsError::InvalidProtobuf {
                detail: "length-delimited field offset overflow".to_owned(),
            })?;
        if end > self.buf.len() {
            return Err(ExtensionsError::InvalidProtobuf {
                detail: format!(
                    "length-delimited field requests {len} bytes, only {} remain",
                    self.buf.len() - self.pos
                ),
            });
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn skip_field(&mut self, wire_type: u8) -> Result<(), ExtensionsError> {
        match wire_type {
            0 => {
                let _ = self.read_varint()?;
                Ok(())
            }
            1 => self.advance(8),
            2 => {
                let _ = self.read_bytes()?;
                Ok(())
            }
            5 => self.advance(4),
            other => Err(ExtensionsError::InvalidProtobuf {
                detail: format!("unsupported protobuf wire type {other}"),
            }),
        }
    }

    fn advance(&mut self, count: usize) -> Result<(), ExtensionsError> {
        let end = self
            .pos
            .checked_add(count)
            .ok_or_else(|| ExtensionsError::InvalidProtobuf {
                detail: "fixed-width field offset overflow".to_owned(),
            })?;
        if end > self.buf.len() {
            return Err(ExtensionsError::InvalidProtobuf {
                detail: "unexpected EOF skipping fixed-width field".to_owned(),
            });
        }
        self.pos = end;
        Ok(())
    }
}

fn decode_crx_file_header(bytes: &[u8]) -> Result<CrxFileHeader, ExtensionsError> {
    let mut reader = ProtoReader::new(bytes);
    let mut sha256_with_rsa = Vec::new();
    let mut sha256_with_ecdsa = Vec::new();
    let mut verified_contents = None;
    let mut signed_header_data: Option<Vec<u8>> = None;

    while !reader.is_eof() {
        let (field_number, wire_type) = reader.read_tag()?;
        match (field_number, wire_type) {
            (2, 2) => {
                let proof_bytes = reader.read_bytes()?;
                sha256_with_rsa.push(decode_asymmetric_key_proof(proof_bytes)?);
            }
            (3, 2) => {
                let proof_bytes = reader.read_bytes()?;
                sha256_with_ecdsa.push(decode_asymmetric_key_proof(proof_bytes)?);
            }
            (4, 2) => {
                verified_contents = Some(reader.read_bytes()?.to_vec());
            }
            (10000, 2) => {
                signed_header_data = Some(reader.read_bytes()?.to_vec());
            }
            (2 | 3 | 4 | 10000, wt) => {
                return Err(ExtensionsError::InvalidProtobuf {
                    detail: format!(
                        "unexpected wire type {wt} for CrxFileHeader field {field_number}"
                    ),
                });
            }
            (_, wt) => reader.skip_field(wt)?,
        }
    }

    let signed_header_data = signed_header_data
        .filter(|b| !b.is_empty())
        .ok_or(ExtensionsError::MissingSignedHeaderData)?;
    let signed_data = decode_signed_data(&signed_header_data)?;

    Ok(CrxFileHeader {
        sha256_with_rsa,
        sha256_with_ecdsa,
        verified_contents,
        signed_header_data,
        signed_data,
    })
}

fn decode_asymmetric_key_proof(bytes: &[u8]) -> Result<AsymmetricKeyProof, ExtensionsError> {
    let mut reader = ProtoReader::new(bytes);
    let mut public_key = Vec::new();
    let mut signature = Vec::new();

    while !reader.is_eof() {
        let (field_number, wire_type) = reader.read_tag()?;
        match (field_number, wire_type) {
            (1, 2) => public_key = reader.read_bytes()?.to_vec(),
            (2, 2) => signature = reader.read_bytes()?.to_vec(),
            (1 | 2, wt) => {
                return Err(ExtensionsError::InvalidProtobuf {
                    detail: format!(
                        "unexpected wire type {wt} for AsymmetricKeyProof field {field_number}"
                    ),
                });
            }
            (_, wt) => reader.skip_field(wt)?,
        }
    }

    Ok(AsymmetricKeyProof {
        public_key,
        signature,
    })
}

fn decode_signed_data(bytes: &[u8]) -> Result<SignedData, ExtensionsError> {
    let mut reader = ProtoReader::new(bytes);
    let mut crx_id_bytes: Option<&[u8]> = None;

    while !reader.is_eof() {
        let (field_number, wire_type) = reader.read_tag()?;
        match (field_number, wire_type) {
            (1, 2) => crx_id_bytes = Some(reader.read_bytes()?),
            (1, wt) => {
                return Err(ExtensionsError::InvalidProtobuf {
                    detail: format!("unexpected wire type {wt} for SignedData.crx_id"),
                });
            }
            (_, wt) => reader.skip_field(wt)?,
        }
    }

    let raw = crx_id_bytes.unwrap_or(&[]);
    if raw.len() != 16 {
        return Err(ExtensionsError::InvalidCrxIdLength { len: raw.len() });
    }
    let mut crx_id = [0u8; 16];
    crx_id.copy_from_slice(raw);
    Ok(SignedData { crx_id })
}

// ---------------------------------------------------------------------------
// Strict ASN.1 DER SubjectPublicKeyInfo extraction for RSA & ECDSA P-256
// ---------------------------------------------------------------------------

fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), ExtensionsError> {
    let Some((&tag, rest)) = input.split_first() else {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "truncated ASN.1 DER element".to_owned(),
        });
    };
    let Some((&len_first, rest)) = rest.split_first() else {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "truncated ASN.1 DER length".to_owned(),
        });
    };
    let (len, rest) = if len_first & 0x80 == 0 {
        (usize::from(len_first), rest)
    } else {
        let num_octets = usize::from(len_first & 0x7f);
        if num_octets == 0 || num_octets > 4 || rest.len() < num_octets {
            return Err(ExtensionsError::SignatureVerificationFailed {
                detail: "invalid ASN.1 DER long length encoding".to_owned(),
            });
        }
        let (len_bytes, tail) = rest.split_at(num_octets);
        if len_bytes[0] == 0 {
            return Err(ExtensionsError::SignatureVerificationFailed {
                detail: "non-canonical ASN.1 DER length with leading zero".to_owned(),
            });
        }
        let mut len: usize = 0;
        for &b in len_bytes {
            len = (len << 8) | usize::from(b);
        }
        if len < 0x80 {
            return Err(ExtensionsError::SignatureVerificationFailed {
                detail: "non-canonical ASN.1 DER long length".to_owned(),
            });
        }
        (len, tail)
    };
    if rest.len() < len {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "ASN.1 DER value truncated".to_owned(),
        });
    }
    let (value, trailing) = rest.split_at(len);
    Ok((tag, value, trailing))
}

fn parse_spki(spki_der: &[u8]) -> Result<(&[u8], &[u8]), ExtensionsError> {
    let (seq_tag, seq_body, trailing) = read_der_tlv(spki_der)?;
    if seq_tag != 0x30 || !trailing.is_empty() {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "SPKI must be a single ASN.1 SEQUENCE".to_owned(),
        });
    }
    let (alg_tag, alg_body, rest) = read_der_tlv(seq_body)?;
    if alg_tag != 0x30 {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "SPKI AlgorithmIdentifier must be an ASN.1 SEQUENCE".to_owned(),
        });
    }
    let (bit_tag, bit_body, rest_after_bit) = read_der_tlv(rest)?;
    if bit_tag != 0x03 || !rest_after_bit.is_empty() {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "SPKI subjectPublicKey must be an ASN.1 BIT STRING".to_owned(),
        });
    }
    let Some((&unused_bits, key_bytes)) = bit_body.split_first() else {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "empty SPKI BIT STRING".to_owned(),
        });
    };
    if unused_bits != 0 {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: format!("SPKI BIT STRING has {unused_bits} unused bits (expected 0)"),
        });
    }
    Ok((alg_body, key_bytes))
}

fn extract_ecdsa_p256_point_from_spki(spki_der: &[u8]) -> Result<&[u8], ExtensionsError> {
    let (alg_body, key_bytes) = parse_spki(spki_der)?;
    let (oid_tag, oid_val, rest) = read_der_tlv(alg_body)?;
    if oid_tag != 0x06 || oid_val != OID_EC_PUBLIC_KEY {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "ECDSA SPKI does not use id-ecPublicKey OID".to_owned(),
        });
    }
    let (curve_tag, curve_val, trailing) = read_der_tlv(rest)?;
    if curve_tag != 0x06 || curve_val != OID_PRIME256V1 || !trailing.is_empty() {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "ECDSA SPKI curve is not NIST P-256 (prime256v1)".to_owned(),
        });
    }
    if key_bytes.len() != 65 || key_bytes[0] != 0x04 {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "ECDSA P-256 public key must be a 65-byte uncompressed SEC1 point".to_owned(),
        });
    }
    Ok(key_bytes)
}

fn extract_rsa_public_key_from_spki(spki_der: &[u8]) -> Result<&[u8], ExtensionsError> {
    let (alg_body, key_bytes) = parse_spki(spki_der)?;
    let (oid_tag, oid_val, rest) = read_der_tlv(alg_body)?;
    if oid_tag != 0x06 || oid_val != OID_RSA_ENCRYPTION {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "RSA SPKI does not use rsaEncryption OID".to_owned(),
        });
    }
    if !rest.is_empty() {
        let (null_tag, null_val, trailing) = read_der_tlv(rest)?;
        if null_tag != 0x05 || !null_val.is_empty() || !trailing.is_empty() {
            return Err(ExtensionsError::SignatureVerificationFailed {
                detail: "RSA SPKI parameters must be ASN.1 NULL".to_owned(),
            });
        }
    }
    if key_bytes.is_empty() {
        return Err(ExtensionsError::SignatureVerificationFailed {
            detail: "RSA SPKI public key payload is empty".to_owned(),
        });
    }
    Ok(key_bytes)
}

// ---------------------------------------------------------------------------
// Hardened Pure-Rust ZIP Unpacker + Atomic Staging Directory Swap
// ---------------------------------------------------------------------------

struct ZipCentralEntry {
    raw_name: String,
    rel_path: PathBuf,
    is_dir: bool,
    is_symlink: bool,
    method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

/// Safely unpack a ZIP buffer into `target_dir` using an atomic sibling staging directory swap.
pub fn unpack_zip_safe(
    zip_bytes: &[u8],
    target_dir: &Path,
    limits: &UnpackLimits,
) -> Result<UnpackSummary, ExtensionsError> {
    let entries = parse_zip_central_directory(zip_bytes, limits)?;

    if !limits.replace_existing && target_dir.exists() {
        return Err(ExtensionsError::TargetAlreadyExists {
            path: target_dir.to_path_buf(),
        });
    }

    let parent_dir = target_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_dir_all_private(parent_dir)?;

    let target_leaf = target_dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ExtensionsError::InvalidZip {
            detail: format!("invalid unpack target directory `{}`", target_dir.display()),
        })?;

    let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let staging_dir = parent_dir.join(format!(".staging-{target_leaf}-{pid}-{nonce}"));
    create_dir_private(&staging_dir)?;
    let mut staging_guard = StagingDirGuard::new(staging_dir.clone());

    let mut total_unpacked_bytes: u64 = 0;
    let mut file_count: usize = 0;
    let mut dir_count: usize = 0;

    for entry in &entries {
        if entry.is_symlink {
            let target_preview = read_symlink_target_preview(zip_bytes, entry);
            return Err(ExtensionsError::ZipSymlinkRejected {
                entry: entry.raw_name.clone(),
                target: target_preview,
            });
        }

        let dest_path = staging_dir.join(&entry.rel_path);
        ensure_no_symlink_ancestors(&staging_dir, &entry.rel_path, &entry.raw_name)?;

        if entry.is_dir {
            if entry.uncompressed_size != 0 {
                return Err(ExtensionsError::InvalidZip {
                    detail: format!(
                        "directory entry `{}` has non-zero uncompressed size {}",
                        entry.raw_name, entry.uncompressed_size
                    ),
                });
            }
            create_dir_all_private(&dest_path)?;
            dir_count += 1;
            continue;
        }

        if let Some(parent) = dest_path.parent() {
            create_dir_all_private(parent)?;
        }

        let compressed_slice = locate_zip_entry_data(zip_bytes, entry)?;
        let remaining = limits
            .max_unpacked_bytes
            .saturating_sub(total_unpacked_bytes);
        if entry.uncompressed_size > remaining {
            return Err(ExtensionsError::ZipUnpackedSizeExceeded {
                limit: limits.max_unpacked_bytes,
            });
        }
        let written = extract_entry_to_file(
            compressed_slice,
            entry,
            &dest_path,
            remaining,
            limits.max_unpacked_bytes,
        )?;
        total_unpacked_bytes = total_unpacked_bytes.checked_add(written).ok_or(
            ExtensionsError::ZipUnpackedSizeExceeded {
                limit: limits.max_unpacked_bytes,
            },
        )?;
        if total_unpacked_bytes > limits.max_unpacked_bytes {
            return Err(ExtensionsError::ZipUnpackedSizeExceeded {
                limit: limits.max_unpacked_bytes,
            });
        }
        file_count += 1;
    }

    if limits.require_manifest {
        let manifest_path = staging_dir.join("manifest.json");
        let meta =
            fs::symlink_metadata(&manifest_path).map_err(|_| ExtensionsError::InvalidManifest {
                detail: "unpacked extension archive does not contain root `manifest.json`"
                    .to_owned(),
            })?;
        if !meta.file_type().is_file() {
            return Err(ExtensionsError::InvalidManifest {
                detail: "root `manifest.json` must be a regular file".to_owned(),
            });
        }
    }

    atomic_swap_directory(&staging_dir, target_dir, limits.replace_existing)?;
    staging_guard.disarm();

    Ok(UnpackSummary {
        target_dir: target_dir.to_path_buf(),
        file_count,
        dir_count,
        total_unpacked_bytes,
    })
}

fn atomic_swap_directory(
    staging_dir: &Path,
    target_dir: &Path,
    replace_existing: bool,
) -> Result<(), ExtensionsError> {
    if !target_dir.exists() {
        fs::rename(staging_dir, target_dir).map_err(|err| ExtensionsError::io(target_dir, err))?;
        return Ok(());
    }

    if !replace_existing {
        return Err(ExtensionsError::TargetAlreadyExists {
            path: target_dir.to_path_buf(),
        });
    }

    let parent = target_dir.parent().unwrap_or_else(|| Path::new("."));
    let leaf = target_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("ext");
    let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
    let backup_dir = parent.join(format!(".backup-{leaf}-{}-{nonce}", std::process::id()));

    fs::rename(target_dir, &backup_dir).map_err(|err| ExtensionsError::io(target_dir, err))?;
    if let Err(err) = fs::rename(staging_dir, target_dir) {
        // Restore previous directory if the swap failed.
        let _ = fs::rename(&backup_dir, target_dir);
        return Err(ExtensionsError::io(target_dir, err));
    }
    // Best-effort cleanup of replaced directory after atomic switch succeeds.
    let _ = fs::remove_dir_all(&backup_dir);
    Ok(())
}

fn parse_zip_central_directory(
    zip_bytes: &[u8],
    limits: &UnpackLimits,
) -> Result<Vec<ZipCentralEntry>, ExtensionsError> {
    let eocd_pos = find_eocd(zip_bytes)?;
    let disk_num = read_u16_le(zip_bytes, eocd_pos + 4)?;
    let cd_start_disk = read_u16_le(zip_bytes, eocd_pos + 6)?;
    if disk_num != 0 || cd_start_disk != 0 {
        return Err(ExtensionsError::InvalidZip {
            detail: "multi-disk ZIP archives are not supported".to_owned(),
        });
    }

    let mut total_entries = u64::from(read_u16_le(zip_bytes, eocd_pos + 10)?);
    let mut cd_size = u64::from(read_u32_le(zip_bytes, eocd_pos + 12)?);
    let mut cd_offset = u64::from(read_u32_le(zip_bytes, eocd_pos + 16)?);

    if total_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        let (z64_entries, z64_size, z64_offset) = parse_zip64_eocd(zip_bytes, eocd_pos)?;
        if total_entries == 0xFFFF {
            total_entries = z64_entries;
        }
        if cd_size == 0xFFFF_FFFF {
            cd_size = z64_size;
        }
        if cd_offset == 0xFFFF_FFFF {
            cd_offset = z64_offset;
        }
    }

    let total_entries_usize =
        usize::try_from(total_entries).map_err(|_| ExtensionsError::ZipFileCountExceeded {
            limit: limits.max_file_count,
        })?;
    if total_entries_usize > limits.max_file_count {
        return Err(ExtensionsError::ZipFileCountExceeded {
            limit: limits.max_file_count,
        });
    }

    let cd_start = usize::try_from(cd_offset).map_err(|_| ExtensionsError::InvalidZip {
        detail: "ZIP central directory offset overflows usize".to_owned(),
    })?;
    let cd_len = usize::try_from(cd_size).map_err(|_| ExtensionsError::InvalidZip {
        detail: "ZIP central directory size overflows usize".to_owned(),
    })?;
    let cd_end = cd_start
        .checked_add(cd_len)
        .ok_or_else(|| ExtensionsError::InvalidZip {
            detail: "ZIP central directory bounds overflow".to_owned(),
        })?;
    if cd_end > eocd_pos {
        return Err(ExtensionsError::InvalidZip {
            detail: "ZIP central directory extends past EOCD".to_owned(),
        });
    }

    let mut cursor = cd_start;
    let mut entries = Vec::with_capacity(total_entries_usize);
    let mut seen_files = BTreeSet::new();
    let mut seen_dirs = BTreeSet::new();

    for _ in 0..total_entries_usize {
        if cursor + 46 > cd_end {
            return Err(ExtensionsError::InvalidZip {
                detail: "truncated ZIP central directory header".to_owned(),
            });
        }
        let sig = read_u32_le(zip_bytes, cursor)?;
        if sig != ZIP_CENTRAL_DIR_HEADER_SIG {
            return Err(ExtensionsError::InvalidZip {
                detail: format!("invalid central directory header signature {sig:#010x}"),
            });
        }
        let version_made_by = read_u16_le(zip_bytes, cursor + 4)?;
        let flags = read_u16_le(zip_bytes, cursor + 8)?;
        if flags & 0x0001 != 0 {
            return Err(ExtensionsError::InvalidZip {
                detail: "encrypted ZIP entries are not supported".to_owned(),
            });
        }
        let method = read_u16_le(zip_bytes, cursor + 10)?;
        let crc32 = read_u32_le(zip_bytes, cursor + 16)?;
        let mut compressed_size = u64::from(read_u32_le(zip_bytes, cursor + 20)?);
        let mut uncompressed_size = u64::from(read_u32_le(zip_bytes, cursor + 24)?);
        let name_len = usize::from(read_u16_le(zip_bytes, cursor + 28)?);
        let extra_len = usize::from(read_u16_le(zip_bytes, cursor + 30)?);
        let comment_len = usize::from(read_u16_le(zip_bytes, cursor + 32)?);
        let external_attrs = read_u32_le(zip_bytes, cursor + 38)?;
        let mut local_header_offset = u64::from(read_u32_le(zip_bytes, cursor + 42)?);

        let name_start = cursor + 46;
        let extra_start = name_start + name_len;
        let comment_start = extra_start + extra_len;
        let next_cursor = comment_start + comment_len;
        if next_cursor > cd_end {
            return Err(ExtensionsError::InvalidZip {
                detail: "ZIP central directory entry extends past central directory".to_owned(),
            });
        }

        let raw_name = std::str::from_utf8(&zip_bytes[name_start..extra_start])
            .map_err(|_| ExtensionsError::ZipPathTraversal {
                entry: "<non-utf8>".to_owned(),
                reason: "entry name is not valid UTF-8".to_owned(),
            })?
            .to_owned();

        if compressed_size == 0xFFFF_FFFF
            || uncompressed_size == 0xFFFF_FFFF
            || local_header_offset == 0xFFFF_FFFF
        {
            apply_zip64_extra_field(
                &zip_bytes[extra_start..comment_start],
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_header_offset,
            )?;
        }

        if method != ZIP_METHOD_STORED && method != ZIP_METHOD_DEFLATED {
            return Err(ExtensionsError::InvalidZip {
                detail: format!(
                    "unsupported ZIP compression method {method} for entry `{raw_name}`"
                ),
            });
        }

        let is_unix = (version_made_by >> 8) == 3;
        let unix_mode = external_attrs >> 16;
        let is_symlink = is_unix && (unix_mode & UNIX_FILE_TYPE_MASK) == UNIX_FILE_TYPE_SYMLINK;
        let is_dir = raw_name.ends_with('/')
            || (is_unix && (unix_mode & UNIX_FILE_TYPE_MASK) == UNIX_FILE_TYPE_DIR);

        let rel_path = validate_zip_entry_path(&raw_name, is_dir, limits.max_path_depth)?;

        // Prevent duplicate files or file-vs-directory collisions across entries.
        if is_dir {
            if seen_files.contains(&rel_path) {
                return Err(ExtensionsError::ZipPathTraversal {
                    entry: raw_name,
                    reason: "directory collides with an existing file path".to_owned(),
                });
            }
            seen_dirs.insert(rel_path.clone());
        } else {
            if !seen_files.insert(rel_path.clone()) {
                return Err(ExtensionsError::ZipPathTraversal {
                    entry: raw_name,
                    reason: "duplicate archive entry path".to_owned(),
                });
            }
            if seen_dirs.contains(&rel_path) {
                return Err(ExtensionsError::ZipPathTraversal {
                    entry: raw_name,
                    reason: "file collides with an existing directory path".to_owned(),
                });
            }
        }
        for ancestor in rel_path.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                break;
            }
            if seen_files.contains(ancestor) {
                return Err(ExtensionsError::ZipPathTraversal {
                    entry: raw_name,
                    reason: "entry traverses through a regular file path".to_owned(),
                });
            }
            seen_dirs.insert(ancestor.to_path_buf());
        }

        entries.push(ZipCentralEntry {
            raw_name,
            rel_path,
            is_dir,
            is_symlink,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });

        cursor = next_cursor;
    }

    Ok(entries)
}

fn find_eocd(zip_bytes: &[u8]) -> Result<usize, ExtensionsError> {
    if zip_bytes.len() < 22 {
        return Err(ExtensionsError::InvalidZip {
            detail: "ZIP archive is smaller than 22-byte EOCD minimum".to_owned(),
        });
    }
    let min_pos = zip_bytes.len().saturating_sub(22 + 65_535);
    let max_pos = zip_bytes.len() - 22;
    for pos in (min_pos..=max_pos).rev() {
        if read_u32_le(zip_bytes, pos)? == ZIP_EOCD_SIG {
            let comment_len = usize::from(read_u16_le(zip_bytes, pos + 20)?);
            if pos + 22 + comment_len == zip_bytes.len() {
                return Ok(pos);
            }
        }
    }
    Err(ExtensionsError::InvalidZip {
        detail: "could not find ZIP End of Central Directory record".to_owned(),
    })
}

fn parse_zip64_eocd(zip_bytes: &[u8], eocd_pos: usize) -> Result<(u64, u64, u64), ExtensionsError> {
    if eocd_pos < 20 {
        return Err(ExtensionsError::InvalidZip {
            detail: "missing ZIP64 EOCD locator".to_owned(),
        });
    }
    let loc_pos = eocd_pos - 20;
    if read_u32_le(zip_bytes, loc_pos)? != ZIP_ZIP64_EOCD_LOCATOR_SIG {
        return Err(ExtensionsError::InvalidZip {
            detail: "invalid ZIP64 EOCD locator signature".to_owned(),
        });
    }
    let z64_offset_u64 = read_u64_le(zip_bytes, loc_pos + 8)?;
    let z64_pos = usize::try_from(z64_offset_u64).map_err(|_| ExtensionsError::InvalidZip {
        detail: "ZIP64 EOCD offset overflows usize".to_owned(),
    })?;
    if z64_pos + 56 > loc_pos || read_u32_le(zip_bytes, z64_pos)? != ZIP_ZIP64_EOCD_SIG {
        return Err(ExtensionsError::InvalidZip {
            detail: "invalid ZIP64 EOCD record".to_owned(),
        });
    }
    let total_entries = read_u64_le(zip_bytes, z64_pos + 32)?;
    let cd_size = read_u64_le(zip_bytes, z64_pos + 40)?;
    let cd_offset = read_u64_le(zip_bytes, z64_pos + 48)?;
    Ok((total_entries, cd_size, cd_offset))
}

fn apply_zip64_extra_field(
    extra: &[u8],
    uncompressed_size: &mut u64,
    compressed_size: &mut u64,
    local_header_offset: &mut u64,
) -> Result<(), ExtensionsError> {
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let header_id = read_u16_le(extra, pos)?;
        let data_size = usize::from(read_u16_le(extra, pos + 2)?);
        let data_start = pos + 4;
        let data_end = data_start + data_size;
        if data_end > extra.len() {
            return Err(ExtensionsError::InvalidZip {
                detail: "truncated ZIP extra field".to_owned(),
            });
        }
        if header_id == 0x0001 {
            let mut inner = data_start;
            if *uncompressed_size == 0xFFFF_FFFF {
                if inner + 8 > data_end {
                    return Err(ExtensionsError::InvalidZip {
                        detail: "truncated ZIP64 uncompressed size".to_owned(),
                    });
                }
                *uncompressed_size = read_u64_le(extra, inner)?;
                inner += 8;
            }
            if *compressed_size == 0xFFFF_FFFF {
                if inner + 8 > data_end {
                    return Err(ExtensionsError::InvalidZip {
                        detail: "truncated ZIP64 compressed size".to_owned(),
                    });
                }
                *compressed_size = read_u64_le(extra, inner)?;
                inner += 8;
            }
            if *local_header_offset == 0xFFFF_FFFF {
                if inner + 8 > data_end {
                    return Err(ExtensionsError::InvalidZip {
                        detail: "truncated ZIP64 local header offset".to_owned(),
                    });
                }
                *local_header_offset = read_u64_le(extra, inner)?;
            }
            return Ok(());
        }
        pos = data_end;
    }
    Err(ExtensionsError::InvalidZip {
        detail: "missing ZIP64 extra field for 64-bit central directory entry".to_owned(),
    })
}

/// Validate a ZIP entry path against zip-slip, absolute paths, drive prefixes, and illegal chars.
pub fn validate_zip_entry_path(
    raw_name: &str,
    is_dir: bool,
    max_depth: usize,
) -> Result<PathBuf, ExtensionsError> {
    if raw_name.is_empty() {
        return Err(ExtensionsError::ZipPathTraversal {
            entry: raw_name.to_owned(),
            reason: "empty entry path".to_owned(),
        });
    }
    if raw_name.contains('\0') {
        return Err(ExtensionsError::ZipPathTraversal {
            entry: raw_name.to_owned(),
            reason: "path contains NUL byte".to_owned(),
        });
    }
    if raw_name.contains('\\') {
        return Err(ExtensionsError::ZipPathTraversal {
            entry: raw_name.to_owned(),
            reason: "path contains backslash separator".to_owned(),
        });
    }
    if raw_name.starts_with('/') {
        return Err(ExtensionsError::ZipPathTraversal {
            entry: raw_name.to_owned(),
            reason: "absolute paths are forbidden".to_owned(),
        });
    }
    let trimmed = if is_dir {
        raw_name.strip_suffix('/').unwrap_or(raw_name)
    } else {
        raw_name
    };
    if trimmed.is_empty() {
        return Err(ExtensionsError::ZipPathTraversal {
            entry: raw_name.to_owned(),
            reason: "path resolves to archive root".to_owned(),
        });
    }
    if trimmed.as_bytes().get(1) == Some(&b':') && trimmed.as_bytes()[0].is_ascii_alphabetic() {
        return Err(ExtensionsError::ZipPathTraversal {
            entry: raw_name.to_owned(),
            reason: "Windows drive-letter prefix is forbidden".to_owned(),
        });
    }

    // Explicitly check slash-separated segments to catch `//`, `.`, and `..`.
    let mut normalized = PathBuf::new();
    let mut depth = 0usize;
    for segment in trimmed.split('/') {
        if segment.is_empty() {
            return Err(ExtensionsError::ZipPathTraversal {
                entry: raw_name.to_owned(),
                reason: "path contains empty segment".to_owned(),
            });
        }
        if segment == "." || segment == ".." {
            return Err(ExtensionsError::ZipPathTraversal {
                entry: raw_name.to_owned(),
                reason: format!("path traversal segment `{segment}` is forbidden"),
            });
        }
        depth += 1;
        if depth > max_depth {
            return Err(ExtensionsError::ZipPathTraversal {
                entry: raw_name.to_owned(),
                reason: format!("path depth {depth} exceeds maximum {max_depth}"),
            });
        }
        normalized.push(segment);
    }

    // Belt-and-suspenders check via `std::path::Path::components()`.
    for comp in normalized.components() {
        match comp {
            Component::Normal(_) => {}
            _ => {
                return Err(ExtensionsError::ZipPathTraversal {
                    entry: raw_name.to_owned(),
                    reason: "path contains non-normal component".to_owned(),
                });
            }
        }
    }

    Ok(normalized)
}

fn locate_zip_entry_data<'a>(
    zip_bytes: &'a [u8],
    entry: &ZipCentralEntry,
) -> Result<&'a [u8], ExtensionsError> {
    let lh_offset =
        usize::try_from(entry.local_header_offset).map_err(|_| ExtensionsError::InvalidZip {
            detail: "local file header offset overflows usize".to_owned(),
        })?;
    if lh_offset + 30 > zip_bytes.len() {
        return Err(ExtensionsError::InvalidZip {
            detail: format!("truncated local file header for `{}`", entry.raw_name),
        });
    }
    let sig = read_u32_le(zip_bytes, lh_offset)?;
    if sig != ZIP_LOCAL_FILE_HEADER_SIG {
        return Err(ExtensionsError::InvalidZip {
            detail: format!(
                "invalid local file header signature {sig:#010x} for `{}`",
                entry.raw_name
            ),
        });
    }
    let local_name_len = usize::from(read_u16_le(zip_bytes, lh_offset + 26)?);
    let local_extra_len = usize::from(read_u16_le(zip_bytes, lh_offset + 28)?);
    let data_start = lh_offset
        .checked_add(30)
        .and_then(|n| n.checked_add(local_name_len))
        .and_then(|n| n.checked_add(local_extra_len))
        .ok_or_else(|| ExtensionsError::InvalidZip {
            detail: format!("local data offset overflow for `{}`", entry.raw_name),
        })?;
    let comp_len =
        usize::try_from(entry.compressed_size).map_err(|_| ExtensionsError::InvalidZip {
            detail: format!("compressed size overflows usize for `{}`", entry.raw_name),
        })?;
    let data_end = data_start
        .checked_add(comp_len)
        .ok_or_else(|| ExtensionsError::InvalidZip {
            detail: format!("compressed data end overflow for `{}`", entry.raw_name),
        })?;
    if data_end > zip_bytes.len() {
        return Err(ExtensionsError::InvalidZip {
            detail: format!("compressed payload truncated for `{}`", entry.raw_name),
        });
    }
    Ok(&zip_bytes[data_start..data_end])
}

fn read_symlink_target_preview(zip_bytes: &[u8], entry: &ZipCentralEntry) -> String {
    let Ok(compressed) = locate_zip_entry_data(zip_bytes, entry) else {
        return "<unreadable>".to_owned();
    };
    let mut buf = Vec::new();
    let res = match entry.method {
        ZIP_METHOD_STORED => {
            let take = compressed.len().min(256);
            buf.extend_from_slice(&compressed[..take]);
            Ok(())
        }
        ZIP_METHOD_DEFLATED => DeflateDecoder::new(compressed)
            .take(256)
            .read_to_end(&mut buf)
            .map(|_| ()),
        _ => return "<unsupported>".to_owned(),
    };
    if res.is_err() {
        return "<corrupt>".to_owned();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn extract_entry_to_file(
    compressed_slice: &[u8],
    entry: &ZipCentralEntry,
    dest_path: &Path,
    remaining_budget: u64,
    total_limit: u64,
) -> Result<u64, ExtensionsError> {
    let mut out = open_private_file_create_new(dest_path)?;
    let mut crc = Crc32Hasher::new();
    let mut written: u64 = 0;

    // Allow reading at most `remaining_budget + 1` bytes so a zip bomb trips immediately.
    let read_cap = remaining_budget.saturating_add(1);
    let mut buf = [0u8; 16 * 1024];

    match entry.method {
        ZIP_METHOD_STORED => {
            let mut reader = compressed_slice.take(read_cap);
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|err| ExtensionsError::io(dest_path, err))?;
                if n == 0 {
                    break;
                }
                written += n as u64;
                if written > remaining_budget {
                    return Err(ExtensionsError::ZipUnpackedSizeExceeded { limit: total_limit });
                }
                crc.update(&buf[..n]);
                out.write_all(&buf[..n])
                    .map_err(|err| ExtensionsError::io(dest_path, err))?;
            }
        }
        ZIP_METHOD_DEFLATED => {
            let mut reader = DeflateDecoder::new(compressed_slice).take(read_cap);
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|err| ExtensionsError::InvalidZip {
                        detail: format!(
                            "deflate decompression failed for `{}`: {err}",
                            entry.raw_name
                        ),
                    })?;
                if n == 0 {
                    break;
                }
                written += n as u64;
                if written > remaining_budget {
                    return Err(ExtensionsError::ZipUnpackedSizeExceeded { limit: total_limit });
                }
                crc.update(&buf[..n]);
                out.write_all(&buf[..n])
                    .map_err(|err| ExtensionsError::io(dest_path, err))?;
            }
        }
        other => {
            return Err(ExtensionsError::InvalidZip {
                detail: format!("unsupported compression method {other}"),
            });
        }
    }

    if written != entry.uncompressed_size {
        return Err(ExtensionsError::ZipEntrySizeMismatch {
            entry: entry.raw_name.clone(),
            declared: entry.uncompressed_size,
            actual: written,
        });
    }

    let actual_crc = crc.finalize();
    if actual_crc != entry.crc32 {
        return Err(ExtensionsError::ZipCrcMismatch {
            entry: entry.raw_name.clone(),
            expected: entry.crc32,
            actual: actual_crc,
        });
    }

    Ok(written)
}

fn ensure_no_symlink_ancestors(
    staging_root: &Path,
    rel_path: &Path,
    raw_name: &str,
) -> Result<(), ExtensionsError> {
    let mut current = staging_root.to_path_buf();
    for component in rel_path.components() {
        current.push(component);
        if let Ok(meta) = fs::symlink_metadata(&current)
            && meta.file_type().is_symlink()
        {
            return Err(ExtensionsError::ZipPathTraversal {
                entry: raw_name.to_owned(),
                reason: format!("ancestor `{}` is a symlink", current.display()),
            });
        }
    }
    Ok(())
}

fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16, ExtensionsError> {
    let slice = buf
        .get(offset..offset + 2)
        .ok_or_else(|| ExtensionsError::InvalidZip {
            detail: "unexpected EOF reading u16".to_owned(),
        })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32, ExtensionsError> {
    let slice = buf
        .get(offset..offset + 4)
        .ok_or_else(|| ExtensionsError::InvalidZip {
            detail: "unexpected EOF reading u32".to_owned(),
        })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_le(buf: &[u8], offset: usize) -> Result<u64, ExtensionsError> {
    let slice = buf
        .get(offset..offset + 8)
        .ok_or_else(|| ExtensionsError::InvalidZip {
            detail: "unexpected EOF reading u64".to_owned(),
        })?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

// ---------------------------------------------------------------------------
// Owner-only (0700 / 0600) directory & file creation helpers
// ---------------------------------------------------------------------------

pub(crate) fn create_dir_private(path: &Path) -> Result<(), ExtensionsError> {
    fs::create_dir(path).map_err(|err| ExtensionsError::io(path, err))?;
    set_owner_only_dir_mode(path)
}

pub(crate) fn create_dir_all_private(path: &Path) -> Result<(), ExtensionsError> {
    if !path.exists() {
        fs::create_dir_all(path).map_err(|err| ExtensionsError::io(path, err))?;
    }
    set_owner_only_dir_mode(path)
}

pub(crate) fn set_owner_only_dir_mode(path: &Path) -> Result<(), ExtensionsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|err| ExtensionsError::io(path, err))?;
    }
    Ok(())
}

pub(crate) fn open_private_file_create_new(path: &Path) -> Result<File, ExtensionsError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
        .map_err(|err| ExtensionsError::io(path, err))
}

struct StagingDirGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingDirGuard {
    const fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

// ---------------------------------------------------------------------------
// Synthetic CRX3 + ZIP archive builder (used for deterministic verification & tests)
// ---------------------------------------------------------------------------

/// Specification for a single entry when assembling a synthetic ZIP archive.
#[derive(Clone, Debug)]
pub struct SyntheticZipEntry {
    pub path: String,
    pub contents: Vec<u8>,
    pub deflate: bool,
    pub is_dir: bool,
    pub is_symlink: bool,
}

impl SyntheticZipEntry {
    /// Regular stored/deflated file entry.
    #[must_use]
    pub fn file(path: impl Into<String>, contents: impl Into<Vec<u8>>, deflate: bool) -> Self {
        Self {
            path: path.into(),
            contents: contents.into(),
            deflate,
            is_dir: false,
            is_symlink: false,
        }
    }

    /// Directory entry.
    #[must_use]
    pub fn dir(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            contents: Vec::new(),
            deflate: false,
            is_dir: true,
            is_symlink: false,
        }
    }

    /// Unix symbolic link entry (used in security tests to verify rejection).
    #[must_use]
    pub fn symlink(path: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            contents: target.into().into_bytes(),
            deflate: false,
            is_dir: false,
            is_symlink: true,
        }
    }
}

/// Assemble a valid ZIP archive byte buffer from synthetic entries (useful for testing).
pub fn build_zip_bytes(entries: &[SyntheticZipEntry]) -> Result<Vec<u8>, ExtensionsError> {
    use flate2::Compression;
    use flate2::write::DeflateEncoder;

    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for entry in entries {
        let local_offset = u32::try_from(out.len()).map_err(|_| ExtensionsError::InvalidZip {
            detail: "synthetic ZIP exceeds 4 GiB".to_owned(),
        })?;
        let name_bytes = entry.path.as_bytes();
        let name_len =
            u16::try_from(name_bytes.len()).map_err(|_| ExtensionsError::InvalidZip {
                detail: "synthetic ZIP entry name too long".to_owned(),
            })?;

        let mut crc = Crc32Hasher::new();
        crc.update(&entry.contents);
        let crc32 = crc.finalize();

        let (method, compressed) = if entry.deflate && !entry.is_dir {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&entry.contents)
                .map_err(ExtensionsError::io_bare)?;
            let data = enc.finish().map_err(ExtensionsError::io_bare)?;
            (ZIP_METHOD_DEFLATED, data)
        } else {
            (ZIP_METHOD_STORED, entry.contents.clone())
        };

        let comp_len =
            u32::try_from(compressed.len()).map_err(|_| ExtensionsError::InvalidZip {
                detail: "compressed entry exceeds u32".to_owned(),
            })?;
        let uncomp_len =
            u32::try_from(entry.contents.len()).map_err(|_| ExtensionsError::InvalidZip {
                detail: "uncompressed entry exceeds u32".to_owned(),
            })?;

        // Local file header (30 bytes + name)
        out.extend_from_slice(&ZIP_LOCAL_FILE_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.extend_from_slice(&uncomp_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        // Central directory header (46 bytes + name)
        let version_made_by: u16 = (3u16 << 8) | 20u16; // Unix
        let unix_mode: u32 = if entry.is_symlink {
            UNIX_FILE_TYPE_SYMLINK | 0o777
        } else if entry.is_dir {
            UNIX_FILE_TYPE_DIR | 0o755
        } else {
            0o100_644
        };
        let external_attrs: u32 = unix_mode << 16;

        central_dir.extend_from_slice(&ZIP_CENTRAL_DIR_HEADER_SIG.to_le_bytes());
        central_dir.extend_from_slice(&version_made_by.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&method.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&crc32.to_le_bytes());
        central_dir.extend_from_slice(&comp_len.to_le_bytes());
        central_dir.extend_from_slice(&uncomp_len.to_le_bytes());
        central_dir.extend_from_slice(&name_len.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central_dir.extend_from_slice(&external_attrs.to_le_bytes());
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = u32::try_from(out.len()).map_err(|_| ExtensionsError::InvalidZip {
        detail: "central directory offset exceeds u32".to_owned(),
    })?;
    let cd_size = u32::try_from(central_dir.len()).map_err(|_| ExtensionsError::InvalidZip {
        detail: "central directory size exceeds u32".to_owned(),
    })?;
    let entry_count = u16::try_from(entries.len()).map_err(|_| ExtensionsError::InvalidZip {
        detail: "entry count exceeds u16".to_owned(),
    })?;

    out.extend_from_slice(&central_dir);

    // EOCD (22 bytes)
    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

/// Sign and package a ZIP payload into a genuine, cryptographically verifiable CRX3 archive
/// using an ephemeral NIST P-256 ECDSA keypair (`ring`), returning `(crx3_bytes, extension_id)`.
pub fn build_signed_crx3_ecdsa(zip_payload: &[u8]) -> Result<(Vec<u8>, String), ExtensionsError> {
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};

    // Standard RFC 5480 X.509 SubjectPublicKeyInfo header for an uncompressed 65-byte P-256 key.
    const P256_SPKI_PREFIX: &[u8; 26] = &[
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
    ];

    let rng = SystemRandom::new();
    let pkcs8 =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).map_err(|_| {
            ExtensionsError::SignatureVerificationFailed {
                detail: "failed to generate ephemeral ECDSA P-256 keypair".to_owned(),
            }
        })?;
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| ExtensionsError::SignatureVerificationFailed {
            detail: "failed to parse generated ECDSA P-256 PKCS#8 key".to_owned(),
        })?;

    let mut spki_der = Vec::with_capacity(26 + 65);
    spki_der.extend_from_slice(P256_SPKI_PREFIX);
    spki_der.extend_from_slice(key_pair.public_key().as_ref());

    let crx_id = crx_id_from_public_key(&spki_der);
    let extension_id = crx_id_to_extension_id(&crx_id);

    // Encode SignedData { crx_id = field 1 }
    let mut signed_header_data = Vec::new();
    encode_proto_bytes(&mut signed_header_data, 1, &crx_id);

    let signed_msg = build_crx3_signed_message(&signed_header_data, zip_payload)?;
    let sig = key_pair.sign(&rng, &signed_msg).map_err(|_| {
        ExtensionsError::SignatureVerificationFailed {
            detail: "failed to sign synthetic CRX3 payload".to_owned(),
        }
    })?;

    // Encode AsymmetricKeyProof { public_key = field 1, signature = field 2 }
    let mut proof_msg = Vec::new();
    encode_proto_bytes(&mut proof_msg, 1, &spki_der);
    encode_proto_bytes(&mut proof_msg, 2, sig.as_ref());

    // Encode CrxFileHeader { sha256_with_ecdsa = field 3, signed_header_data = field 10000 }
    let mut header_msg = Vec::new();
    encode_proto_bytes(&mut header_msg, 3, &proof_msg);
    encode_proto_bytes(&mut header_msg, 10000, &signed_header_data);

    let header_len =
        u32::try_from(header_msg.len()).map_err(|_| ExtensionsError::TruncatedCrx {
            detail: "synthetic CRX3 header exceeds u32".to_owned(),
        })?;

    let mut crx = Vec::with_capacity(12 + header_msg.len() + zip_payload.len());
    crx.extend_from_slice(CRX3_MAGIC);
    crx.extend_from_slice(&CRX3_VERSION.to_le_bytes());
    crx.extend_from_slice(&header_len.to_le_bytes());
    crx.extend_from_slice(&header_msg);
    crx.extend_from_slice(zip_payload);

    Ok((crx, extension_id))
}

/// Helper to read a regular file map from a ZIP buffer without writing to disk (diagnostics/tests).
pub fn list_zip_entries(
    zip_bytes: &[u8],
    limits: &UnpackLimits,
) -> Result<BTreeMap<PathBuf, u64>, ExtensionsError> {
    let entries = parse_zip_central_directory(zip_bytes, limits)?;
    let mut out = BTreeMap::new();
    for entry in entries {
        if entry.is_symlink {
            let target = read_symlink_target_preview(zip_bytes, &entry);
            return Err(ExtensionsError::ZipSymlinkRejected {
                entry: entry.raw_name,
                target,
            });
        }
        if !entry.is_dir {
            out.insert(entry.rel_path, entry.uncompressed_size);
        }
    }
    Ok(out)
}

fn encode_proto_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn encode_proto_bytes(out: &mut Vec<u8>, field_number: u32, payload: &[u8]) {
    let tag = (u64::from(field_number) << 3) | 2;
    encode_proto_varint(out, tag);
    encode_proto_varint(out, payload.len() as u64);
    out.extend_from_slice(payload);
}
