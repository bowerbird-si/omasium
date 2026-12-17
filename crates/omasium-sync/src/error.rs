//! Error types for the `omasium-sync` multi-device sync engine.

use crate::boundary::TrustTier;
use crate::oplog::SyncCategory;
use thiserror::Error;

/// Unified error type across all `omasium-sync` transports, CRDT merge logic,
/// cryptography, and trust-boundary enforcement.
#[derive(Debug, Error)]
pub enum SyncError {
    /// Hard refusal by the Tier-C / Tier-B trust boundary firewall (`docs/sync.md` §2).
    #[error("trust boundary violation ({tier:?}) for '{kind}': {reason}")]
    BoundaryViolation {
        tier: TrustTier,
        kind: String,
        reason: String,
    },

    /// Operation category is disabled by the active `SyncConfig` / `CategoryFilter`.
    #[error("sync category '{0:?}' is disabled by configuration")]
    CategoryDisabled(SyncCategory),

    /// Device identifier failed validation (empty, too long, or unsafe path characters).
    #[error("invalid device_id '{0}': must be 1..=128 ASCII [A-Za-z0-9_-] characters")]
    InvalidDeviceId(String),

    /// Malformed or schema-incompatible sync operation envelope.
    #[error("invalid sync operation: {0}")]
    InvalidOp(String),

    /// Foreign-shard write attempt (device tried to write into another device's shard).
    #[error(
        "foreign shard write refused: local device '{local}' cannot write shard for '{target}'"
    )]
    ForeignShardWrite { local: String, target: String },

    /// Cryptographic operation failed (AEAD tag mismatch, AAD tamper, HKDF, Ed25519, KDF).
    #[error("cryptographic failure: {0}")]
    CryptoError(String),

    /// Peer is not explicitly paired (or has been revoked).
    #[error("unpaired or revoked peer '{0}'")]
    UnpairedPeer(String),

    /// Short Authentication String (SAS) mismatch during interactive peer pairing.
    #[error("SAS verification failed: expected '{expected}', confirmed '{actual}'")]
    SasMismatch { expected: String, actual: String },

    /// Explicit human confirmation is required before exporting or importing a Tier-B
    /// one-time profile transfer bundle.
    #[error("explicit user confirmation is required for one-time profile transfer")]
    TransferNotConfirmed,

    /// One-time profile transfer bundle has passed its expiry timestamp.
    #[error("profile transfer bundle expired at {expires_at_ms}ms (current time {now_ms}ms)")]
    BundleExpired { expires_at_ms: u64, now_ms: u64 },

    /// Single-use nonce replay detected on a one-time profile transfer bundle.
    #[error("single-use transfer nonce '{0}' has already been consumed")]
    NonceReused(String),

    /// Requested workspace was not found on the peer device.
    #[error("workspace '{workspace}' not found on device '{device}'")]
    WorkspaceNotFound { device: String, workspace: String },

    /// Underlying `omasium-store` SQLite error.
    #[error("store error: {0}")]
    Store(#[from] omasium_store::StoreError),

    /// Hybrid Logical Clock error.
    #[error("HLC error: {0}")]
    Hlc(#[from] omasium_store::HlcError),

    /// Standard filesystem I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Base64 decoding error.
    #[error("base64 decode error: {0}")]
    Base64(String),
}
