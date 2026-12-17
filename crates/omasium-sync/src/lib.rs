//! Local-first Multi-Device Sync Engine (`omasium-sync`) with three pluggable
//! transports, strict Tier-A / Tier-B / Tier-C trust boundaries, deterministic
//! HLC CRDT merge, delete-wins tombstones, and zero-knowledge client-side E2EE.
//!
//! Implements `docs/sync.md` §1–§6 (`BWB-1623`–`BWB-1628`, `BWB-1630`–`BWB-1634`):
//! - **Op-log & CRDT merge** (`oplog`, `merge`, `engine`): versioned append-only
//!   `SyncOp` envelopes keyed by `(device_id, seq)`, per-field LWW by
//!   `(HlcTimestamp, device_id, seq)`, delete-wins tombstones with configurable
//!   retention GC, content-addressed Markdown conflict copies, and per-category
//!   opt-in filtering honoring `SyncConfig`.
//! - **Trust boundary firewall** (`boundary`): compile-time sealed
//!   [`SyncableTierA`] trait plus runtime [`TrustBoundaryFirewall`] refusing
//!   ALL Tier-C data everywhere and confining Tier-B sign-in/cookie artifacts
//!   strictly to explicit, user-confirmed, one-time encrypted
//!   [`ProfileTransferBundle`] transfers.
//! - **Mode 1 · Manual / Folder / Git** (`folder`): zero-conflict per-device
//!   JSONL shards (`devices/<device_id>.jsonl`), Reading List `.md` mirrors,
//!   and atomic plaintext/passphrase-encrypted snapshot bundles.
//! - **Mode 2 · Tailscale Direct P2P & Headless Relay** (`tailscale`):
//!   `LocalAPI` status parser, Ed25519 device identities + 6-word SAS pairing,
//!   always-on [`HeadlessRelay`] (`omasium sync relay`) for sleeping laptops,
//!   `"Other devices"` open-tab registry, [`SendTabPacket`],
//!   [`PullWorkspaceRequest`], and one-time encrypted [`ProfileTransferBundle`].
//! - **Mode 3 · Bowerbird Account Zero-Knowledge E2EE** (`e2ee`): `ring`
//!   `HKDF-SHA256` subkey derivation + `ChaCha20-Poly1305` / `AES-256-GCM` AEAD
//!   with structured AAD binding, key-rotation epochs, recovery passphrase
//!   wrapping, and zero-knowledge [`BowerbirdRelay`].

pub mod boundary;
pub mod e2ee;
pub mod engine;
pub mod error;
pub mod folder;
pub mod merge;
pub mod oplog;
pub mod tailscale;

pub use boundary::{
    DataArtifactKind, RawSyncCandidate, SyncableTierA, TrustBoundaryFirewall, TrustTier,
};
pub use e2ee::{
    AEAD_NONCE_LEN, BowerbirdClient, BowerbirdRelay, CipherSuite, DEFAULT_KDF_ITERATIONS,
    ENVELOPE_SALT_LEN, EncryptedEnvelope, EnvelopeHeader, EnvelopePayloadKind, KeyRing,
    MASTER_KEY_LEN, PassphraseCiphertext, StoredRelayEnvelope, SyncMasterKey, WrappedMasterKey,
    open_with_passphrase, seal_with_passphrase, unwrap_master_key, wrap_master_key,
};
pub use engine::{RemoteApplySummary, SyncEngine, SyncStatus};
pub use error::SyncError;
pub use folder::{
    DeviceCursorRecord, FolderSyncReport, FolderTransport, SyncBundle, export_bundle,
    export_bundle_with_kdf, import_bundle,
};
pub use merge::{
    ApplyOutcome, BodyConflictCopy, BodyRevision, DEFAULT_TOMBSTONE_RETENTION_MS, EntityState,
    GcReport, LwwField, LwwStamp, MaterializedNote, MaterializedReadingItem, StoreSyncReport,
    SyncState, TombstoneGcPolicy, TombstoneRecord, VersionedTabSnapshot,
};
pub use oplog::{
    CategoryFilter, DeviceId, DeviceTabSnapshot, EntityKey, OpKey, OpenTabEntry,
    SYNC_SCHEMA_VERSION, SyncBookmark, SyncCategory, SyncFolder, SyncHistoryVisit, SyncNote,
    SyncOp, SyncPayload, SyncPin, SyncProfile, SyncReadingItem, SyncRoutingRule,
    SyncShieldOverride, SyncWorkspace, sha256_hex,
};
pub use tailscale::{
    ConsumedNonceRegistry, DEFAULT_DBSC_WARNING, DEFAULT_TAILSCALED_SOCKET_PATH, DeviceIdentity,
    ED25519_PUBLIC_KEY_LEN, HeadlessRelay, MockTailscaleDiscovery, OtherDevicesRegistry,
    PairedPeer, PeerDescriptor, PeerRegistry, ProfileTransferBundle, ProfileTransferItem,
    ProfileTransferPayload, PullWorkspaceRequest, PullWorkspaceResponse, RelayInboxPayload,
    RelaySegment, SendTabPacket, StoredInboxMessage, TRANSFER_SALT_LEN, TailnetNodeInfo,
    TailscalePeerDiscovery, compute_sas, parse_tailscale_localapi_status, send_tab,
};
