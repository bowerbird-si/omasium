//! Typed error definitions for `omasium-extensions` (`BWB-1673`, `docs/auth-extensions.md`).

use std::path::PathBuf;
use thiserror::Error;

/// Unified error type for CRX3 verification/unpacking, MV3 manifest parsing,
/// profile-scoped extension registry management, and Linux `NativeMessagingHosts` projection.
#[derive(Debug, Error)]
pub enum ExtensionsError {
    /// CRX header does not begin with the `"Cr24"` magic sequence.
    #[error("invalid CRX magic header (expected `Cr24`)")]
    InvalidCrxMagic,

    /// CRX package format version is not version 3.
    #[error("unsupported CRX format version {version} (only CRX3 is supported)")]
    UnsupportedCrxVersion { version: u32 },

    /// CRX archive is truncated or has an out-of-bounds header length.
    #[error("truncated or malformed CRX3 container: {detail}")]
    TruncatedCrx { detail: String },

    /// CRX3 protobuf wire format could not be decoded.
    #[error("invalid CRX3 protobuf header: {detail}")]
    InvalidProtobuf { detail: String },

    /// `CrxFileHeader.signed_header_data` (field 10000) is missing or empty.
    #[error("CRX3 header missing required `signed_header_data` (field 10000)")]
    MissingSignedHeaderData,

    /// `SignedData.crx_id` (field 1) is missing or does not contain exactly 16 bytes.
    #[error("CRX3 `SignedData.crx_id` must be exactly 16 bytes, got {len}")]
    InvalidCrxIdLength { len: usize },

    /// CRX3 header contains neither RSA nor ECDSA asymmetric key proofs.
    #[error("CRX3 header contains no RSA or ECDSA asymmetric key proofs")]
    NoAsymmetricProofs,

    /// None of the CRX3 public keys hash to `SignedData.crx_id`.
    #[error("no CRX3 proof public key matches `SignedData.crx_id`")]
    CrxIdProofMismatch,

    /// Cryptographic verification of a CRX3 asymmetric proof failed.
    #[error("CRX3 signature verification failed: {detail}")]
    SignatureVerificationFailed { detail: String },

    /// Unpacked or verified CRX3 ID does not match the caller's expected extension ID.
    #[error("extension ID mismatch: expected `{expected}`, got `{actual}`")]
    ExpectedExtensionIdMismatch { expected: String, actual: String },

    /// ZIP container structure is invalid, corrupted, encrypted, or uses an unsupported method.
    #[error("invalid ZIP archive: {detail}")]
    InvalidZip { detail: String },

    /// Decompressed ZIP entry CRC-32 does not match the header checksum.
    #[error("ZIP CRC-32 mismatch for `{entry}`: expected {expected:#010x}, got {actual:#010x}")]
    ZipCrcMismatch {
        entry: String,
        expected: u32,
        actual: u32,
    },

    /// ZIP entry path attempted zip-slip, absolute path, invalid characters, or symlink escape.
    #[error("rejected unsafe ZIP path `{entry}`: {reason}")]
    ZipPathTraversal { entry: String, reason: String },

    /// ZIP archive contained a symbolic link entry (rejected to prevent symlink escape attacks).
    #[error("rejected symlink entry `{entry}` -> `{target}` inside extension archive")]
    ZipSymlinkRejected { entry: String, target: String },

    /// ZIP archive exceeded the maximum allowed file/entry count.
    #[error("ZIP archive exceeds maximum entry limit of {limit}")]
    ZipFileCountExceeded { limit: usize },

    /// ZIP archive exceeded the maximum allowed total unpacked byte budget.
    #[error("ZIP archive exceeds maximum unpacked size limit of {limit} bytes")]
    ZipUnpackedSizeExceeded { limit: u64 },

    /// Decompressed entry size did not match the declared uncompressed length.
    #[error(
        "ZIP entry `{entry}` size mismatch: declared {declared} bytes, unpacked {actual} bytes"
    )]
    ZipEntrySizeMismatch {
        entry: String,
        declared: u64,
        actual: u64,
    },

    /// `manifest.json` could not be parsed or is missing required fields.
    #[error("invalid extension manifest: {detail}")]
    InvalidManifest { detail: String },

    /// Chrome extension ID is malformed (must be 32 lowercase ASCII letters in `a..=p`).
    #[error("invalid Chrome extension ID `{id}` (expected 32 lowercase characters in `a..=p`)")]
    InvalidExtensionId { id: String },

    /// Profile name is empty or contains unsafe path characters.
    #[error("invalid profile name `{name}`: {reason}")]
    InvalidProfileName { name: String, reason: String },

    /// Extension ID was not found in the profile's installed extension registry.
    #[error("extension `{id}` is not installed in this profile")]
    ExtensionNotFound { id: String },

    /// Attempted to pin a third extension when the 2-slot top-bar limit is already full.
    #[error(
        "top-bar pinned extension limit reached ({max} max, currently pinned: {current:?}); unpin or replace an existing slot instead"
    )]
    PinnedLimitReached { max: usize, current: Vec<String> },

    /// Requested 1-based pin slot index is outside `1..=max`.
    #[error("invalid top-bar pin slot {slot} (must be within 1..={max})")]
    InvalidPinSlot { slot: usize, max: usize },

    /// Target directory already exists and replacement was not requested.
    #[error("target directory already exists: {}", path.display())]
    TargetAlreadyExists { path: PathBuf },

    /// Extension directory path contains a comma, which conflicts with CEF's `--load-extension` CSV format.
    #[error("extension path `{}` contains `,`, which cannot be passed to CEF `--load-extension`", path.display())]
    InvalidExtensionPathForCef { path: PathBuf },

    /// Extension version string is invalid.
    #[error("invalid extension version `{raw}`: {reason}")]
    InvalidVersion { raw: String, reason: String },

    /// Update manifest XML or update URL is invalid.
    #[error("invalid extension update manifest: {detail}")]
    InvalidUpdateManifest { detail: String },

    /// Filesystem I/O failure.
    #[error("I/O error{}: {source}", path.as_ref().map_or_else(String::new, |p| format!(" at `{}`", p.display())))]
    Io {
        path: Option<PathBuf>,
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization failure.
    #[error("JSON error ({context}): {source}")]
    Json {
        context: String,
        #[source]
        source: serde_json::Error,
    },
}

impl ExtensionsError {
    /// Wrap a `std::io::Error` with an associated filesystem path.
    #[must_use]
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }

    /// Wrap a `std::io::Error` without a specific path.
    #[must_use]
    pub const fn io_bare(source: std::io::Error) -> Self {
        Self::Io { path: None, source }
    }

    /// Wrap a `serde_json::Error` with context.
    #[must_use]
    pub fn json(context: impl Into<String>, source: serde_json::Error) -> Self {
        Self::Json {
            context: context.into(),
            source,
        }
    }
}
