//! Mode 2 · Tailscale Direct P2P, Headless Relay (`omasium sync relay`),
//! Cross-Device Actions (`"Other devices"`, `SendTabPacket`,
//! `PullWorkspaceRequest`), and One-Time Encrypted `ProfileTransferBundle`
//! (`docs/sync.md` §4 Mode 2 & §2 Tier B).

use crate::boundary::{DataArtifactKind, TrustBoundaryFirewall};
use crate::e2ee::{
    AEAD_NONCE_LEN, CipherSuite, EncryptedEnvelope, MASTER_KEY_LEN, aead_open_raw, aead_seal_raw,
    decode_b64_exact, fill_random, push_len_prefixed,
};
use crate::error::SyncError;
use crate::folder::atomic_write_file;
use crate::merge::SyncState;
use crate::oplog::{
    DeviceId, DeviceTabSnapshot, OpenTabEntry, SYNC_SCHEMA_VERSION, SyncPin, sha256_hex,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use omasium_store::HlcTimestamp;
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use zeroize::Zeroize;

/// Default local Tailscale daemon socket path (`docs/sync.md` §4 Mode 2).
pub const DEFAULT_TAILSCALED_SOCKET_PATH: &str = "/var/run/tailscale/tailscaled.sock";

/// Standard user-facing warning attached to every one-time [`ProfileTransferBundle`].
pub const DEFAULT_DBSC_WARNING: &str = "One-time encrypted profile bootstrap: sites using Device Bound Session Credentials (DBSC) or rotating refresh tokens may still ask to re-verify on the destination device. Continuous live cookie syncing remains disabled.";

/// Ed25519 public key length in bytes.
pub const ED25519_PUBLIC_KEY_LEN: usize = 32;
/// Salt length in bytes for one-time [`ProfileTransferBundle`] HKDF derivation.
pub const TRANSFER_SALT_LEN: usize = 32;

/// 256-word curated lowercase English wordlist used to format 6-word Short
/// Authentication Strings (SAS) during interactive Tailscale peer pairing.
const SAS_WORDLIST: [&str; 256] = [
    "acorn", "agate", "alder", "amber", "anchor", "anise", "apple", "apron", "arbor", "arrow",
    "aspen", "aster", "atlas", "attic", "avoca", "badge", "baker", "balsa", "banjo", "baron",
    "basil", "basin", "bayou", "beach", "beech", "berry", "bison", "blade", "blaze", "bloom",
    "board", "bough", "boxer", "braid", "brass", "brier", "brine", "brook", "brush", "cabin",
    "cable", "cacao", "cairn", "camel", "canal", "canoe", "caper", "cargo", "carob", "cedar",
    "cello", "chalk", "chard", "chasm", "chess", "chime", "cider", "civet", "clamp", "clove",
    "coach", "coast", "cobra", "cocoa", "comet", "conch", "coral", "cornet", "crane", "creek",
    "crest", "crisp", "crown", "crypt", "cumin", "curio", "cypress", "daisy", "delta", "depot",
    "diner", "dingo", "diver", "dodge", "donor", "dowel", "drake", "drift", "drone", "druid",
    "dunes", "eagle", "easel", "ebony", "egret", "elder", "ember", "enamel", "epoch", "ergot",
    "fable", "facet", "falcon", "fauna", "ferry", "fiber", "field", "finch", "fjord", "flint",
    "flora", "flute", "forge", "fossa", "foyer", "frame", "frost", "fungi", "gable", "gavel",
    "gecko", "genie", "ginger", "glade", "gleam", "glint", "globe", "gnome", "gorse", "grain",
    "grape", "gravel", "grove", "guild", "gusto", "harbor", "hazel", "heath", "hedge", "helix",
    "heron", "hiker", "holly", "honey", "hovel", "humus", "hydra", "ibis", "icicle", "igloo",
    "index", "indigo", "inlet", "ivory", "jabot", "jade", "jaunt", "jelly", "jetty", "jewel",
    "joker", "joust", "juniper", "kapok", "kayak", "kestrel", "ketch", "khaki", "kiln", "kiosk",
    "knoll", "koala", "krill", "label", "larch", "laser", "latch", "laurel", "ledge", "lemur",
    "lilac", "linen", "llama", "loach", "lodge", "lotus", "loupe", "lucid", "lupin", "lynx",
    "macaw", "magma", "maize", "mango", "manor", "maple", "marsh", "mason", "mauve", "meadow",
    "melon", "merle", "mesa", "midge", "mirth", "mocha", "modal", "molar", "moose", "morel",
    "mossy", "mural", "myrrh", "nacre", "nadir", "nanny", "navel", "nexus", "niche", "noble",
    "nomad", "north", "notch", "novel", "nymph", "oaken", "oasis", "ochre", "olive", "omega",
    "onion", "onyx", "opal", "orbit", "oriel", "osier", "otter", "ounce", "ovoid", "owl", "oxide",
    "ozone", "pagoda", "palms", "panda", "panel", "pansy", "papaya", "parch", "parka", "patio",
    "peach", "pearl", "pecan", "peony", "perch",
];

// ---------------------------------------------------------------------------
// Tailscale LocalAPI Discovery (`docs/sync.md` §4 Mode 2)
// ---------------------------------------------------------------------------

/// Node metadata discovered from Tailscale's `/localapi/v0/status` endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailnetNodeInfo {
    pub tailnet_node_id: String,
    pub host_name: String,
    pub dns_name: String,
    pub tailscale_ips: Vec<String>,
    pub online: bool,
    pub tags: Vec<String>,
    pub advertises_omasium_sync: bool,
    pub is_relay: bool,
}

/// Discovery abstraction allowing headless tests to inject mock Tailscale
/// `LocalAPI` status responses without requiring a running `tailscaled`.
pub trait TailscalePeerDiscovery {
    fn discover_peers(&self) -> Result<Vec<TailnetNodeInfo>, SyncError>;
}

/// Static/in-memory [`TailscalePeerDiscovery`] implementation for headless tests.
#[derive(Clone, Debug, Default)]
pub struct MockTailscaleDiscovery {
    peers: Vec<TailnetNodeInfo>,
}

impl MockTailscaleDiscovery {
    #[must_use]
    pub fn new(peers: Vec<TailnetNodeInfo>) -> Self {
        Self { peers }
    }
}

impl TailscalePeerDiscovery for MockTailscaleDiscovery {
    fn discover_peers(&self) -> Result<Vec<TailnetNodeInfo>, SyncError> {
        Ok(self.peers.clone())
    }
}

/// Parse a Tailscale `LocalAPI` `/localapi/v0/status` JSON payload into
/// [`TailnetNodeInfo`] peer descriptors.
pub fn parse_tailscale_localapi_status(raw_json: &str) -> Result<Vec<TailnetNodeInfo>, SyncError> {
    #[derive(Deserialize)]
    struct LocalApiPeer {
        #[serde(rename = "ID", default)]
        id: String,
        #[serde(rename = "HostName", default)]
        host_name: String,
        #[serde(rename = "DNSName", default)]
        dns_name: String,
        #[serde(rename = "TailscaleIPs", default)]
        tailscale_ips: Vec<String>,
        #[serde(rename = "Online", default)]
        online: bool,
        #[serde(rename = "Tags", default)]
        tags: Vec<String>,
    }

    #[derive(Deserialize)]
    struct LocalApiStatus {
        #[serde(rename = "Peer", default)]
        peer: BTreeMap<String, LocalApiPeer>,
    }

    let status: LocalApiStatus = serde_json::from_str(raw_json)?;
    let mut nodes = Vec::new();
    for (pub_key, p) in status.peer {
        let advertises_sync = p
            .tags
            .iter()
            .any(|t| t == "tag:omasium-sync" || t == "tag:omasium-relay");
        let is_relay = p.tags.iter().any(|t| t == "tag:omasium-relay");
        nodes.push(TailnetNodeInfo {
            tailnet_node_id: if p.id.is_empty() { pub_key } else { p.id },
            host_name: p.host_name,
            dns_name: p.dns_name,
            tailscale_ips: p.tailscale_ips,
            online: p.online,
            tags: p.tags,
            advertises_omasium_sync: advertises_sync,
            is_relay,
        });
    }
    nodes.sort_by(|a, b| {
        a.host_name
            .cmp(&b.host_name)
            .then_with(|| a.tailnet_node_id.cmp(&b.tailnet_node_id))
    });
    Ok(nodes)
}

// ---------------------------------------------------------------------------
// Ed25519 Device Identity, SAS Verification & Explicit Peer Pairing
// ---------------------------------------------------------------------------

/// Public identity descriptor exchanged during Tailscale peer discovery and
/// explicit pairing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerDescriptor {
    pub device_id: DeviceId,
    pub device_name: String,
    pub tailnet_node_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tailnet_ip: Option<String>,
    pub ed25519_public_key_b64: String,
    pub is_relay: bool,
}

impl PeerDescriptor {
    /// Decode and validate the 32-byte raw Ed25519 public key.
    pub fn public_key_bytes(&self) -> Result<[u8; ED25519_PUBLIC_KEY_LEN], SyncError> {
        decode_b64_exact::<ED25519_PUBLIC_KEY_LEN>(
            &self.ed25519_public_key_b64,
            "ed25519_public_key",
        )
    }
}

/// Local device cryptographic identity backed by an Ed25519 keypair (`ring`).
pub struct DeviceIdentity {
    pub device_id: DeviceId,
    pub device_name: String,
    pub tailnet_node_id: String,
    pub tailnet_ip: Option<String>,
    pub is_relay: bool,
    keypair: Ed25519KeyPair,
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id)
            .field("device_name", &self.device_name)
            .field("tailnet_node_id", &self.tailnet_node_id)
            .field("is_relay", &self.is_relay)
            .field("keypair", &"[REDACTED]")
            .finish()
    }
}

impl DeviceIdentity {
    /// Generate a fresh random Ed25519 device identity.
    pub fn generate(
        device_id: DeviceId,
        device_name: impl Into<String>,
        tailnet_node_id: impl Into<String>,
        tailnet_ip: Option<String>,
        is_relay: bool,
    ) -> Result<Self, SyncError> {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
            .map_err(|_| SyncError::CryptoError("Ed25519 keygen failed".to_owned()))?;
        let keypair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
            .map_err(|_| SyncError::CryptoError("Ed25519 pkcs8 parse failed".to_owned()))?;
        Ok(Self {
            device_id,
            device_name: device_name.into(),
            tailnet_node_id: tailnet_node_id.into(),
            tailnet_ip,
            is_relay,
            keypair,
        })
    }

    /// Raw 32-byte Ed25519 public key.
    #[must_use]
    pub fn public_key_bytes(&self) -> [u8; ED25519_PUBLIC_KEY_LEN] {
        let mut out = [0u8; ED25519_PUBLIC_KEY_LEN];
        out.copy_from_slice(self.keypair.public_key().as_ref());
        out
    }

    /// Export this device's public [`PeerDescriptor`].
    #[must_use]
    pub fn descriptor(&self) -> PeerDescriptor {
        PeerDescriptor {
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            tailnet_node_id: self.tailnet_node_id.clone(),
            tailnet_ip: self.tailnet_ip.clone(),
            ed25519_public_key_b64: B64.encode(self.public_key_bytes()),
            is_relay: self.is_relay,
        }
    }

    /// Sign `message` with this device's Ed25519 private key and return Base64.
    #[must_use]
    pub fn sign_b64(&self, message: &[u8]) -> String {
        let sig = self.keypair.sign(message);
        B64.encode(sig.as_ref())
    }
}

/// Compute the deterministic symmetric 6-word Short Authentication String (SAS)
/// for pairing two Tailscale peers (`docs/sync.md` §4 Mode 2).
///
/// Sorting `(pk_a, pk_b)` guarantees both devices display the exact same 6 words.
#[must_use]
pub fn compute_sas(
    pk_a: &[u8; ED25519_PUBLIC_KEY_LEN],
    pk_b: &[u8; ED25519_PUBLIC_KEY_LEN],
) -> String {
    let (lo, hi) = if pk_a <= pk_b {
        (pk_a, pk_b)
    } else {
        (pk_b, pk_a)
    };
    let mut hasher = Sha256::new();
    hasher.update(b"omasium-tailscale-sas-v1");
    hasher.update(lo);
    hasher.update(hi);
    let digest = hasher.finalize();
    let words: Vec<&'static str> = digest[..6]
        .iter()
        .map(|&b| SAS_WORDLIST[usize::from(b)])
        .collect();
    words.join("-")
}

/// Record of an explicitly paired and SAS-verified Tailscale peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedPeer {
    pub descriptor: PeerDescriptor,
    pub verified_sas: String,
    pub paired_at_ms: u64,
}

/// Registry of explicitly paired Tailscale peers; unpaired and revoked peers
/// are strictly refused even on the same tailnet.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerRegistry {
    paired: BTreeMap<DeviceId, PairedPeer>,
    revoked: BTreeSet<DeviceId>,
}

impl PeerRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pair `peer` after explicit human verification of `confirmed_sas`.
    pub fn pair_peer(
        &mut self,
        local: &DeviceIdentity,
        peer: PeerDescriptor,
        confirmed_sas: &str,
        paired_at_ms: u64,
    ) -> Result<PairedPeer, SyncError> {
        let peer_pk = peer.public_key_bytes()?;
        let expected_sas = compute_sas(&local.public_key_bytes(), &peer_pk);
        if confirmed_sas.trim() != expected_sas {
            return Err(SyncError::SasMismatch {
                expected: expected_sas,
                actual: confirmed_sas.trim().to_owned(),
            });
        }
        self.revoked.remove(&peer.device_id);
        let record = PairedPeer {
            descriptor: peer.clone(),
            verified_sas: expected_sas,
            paired_at_ms,
        };
        self.paired.insert(peer.device_id, record.clone());
        Ok(record)
    }

    /// Revoke/unpair a peer (`omasium sync unpair <device>`).
    pub fn unpair_peer(&mut self, device_id: &DeviceId) -> bool {
        let removed = self.paired.remove(device_id).is_some();
        self.revoked.insert(device_id.clone());
        removed
    }

    /// Check whether `device_id` is actively paired and not revoked.
    #[must_use]
    pub fn is_paired(&self, device_id: &DeviceId) -> bool {
        !self.revoked.contains(device_id) && self.paired.contains_key(device_id)
    }

    /// Return the [`PairedPeer`] record for `device_id`, or
    /// [`SyncError::UnpairedPeer`] if unpaired or revoked.
    pub fn require_paired(&self, device_id: &DeviceId) -> Result<&PairedPeer, SyncError> {
        if self.revoked.contains(device_id) {
            return Err(SyncError::UnpairedPeer(format!("{device_id} (revoked)")));
        }
        self.paired
            .get(device_id)
            .ok_or_else(|| SyncError::UnpairedPeer(device_id.to_string()))
    }

    /// List all currently paired peers.
    #[must_use]
    pub fn list_paired(&self) -> Vec<&PairedPeer> {
        self.paired.values().collect()
    }

    /// Verify an Ed25519 signature over `message` from `sender`.
    pub fn verify_signature(
        &self,
        sender: &DeviceId,
        message: &[u8],
        signature_b64: &str,
    ) -> Result<(), SyncError> {
        let peer = self.require_paired(sender)?;
        let pk = peer.descriptor.public_key_bytes()?;
        let sig = B64
            .decode(signature_b64)
            .map_err(|e| SyncError::Base64(format!("signature: {e}")))?;
        UnparsedPublicKey::new(&ED25519, &pk)
            .verify(message, &sig)
            .map_err(|_| {
                SyncError::CryptoError(format!(
                    "Ed25519 signature verification failed for '{sender}'"
                ))
            })
    }
}

// ---------------------------------------------------------------------------
// Cross-Device Actions: "Other devices", Send Tab, Pull Workspace
// ---------------------------------------------------------------------------

/// `"Other devices"` open-tab registry maintained on each paired device.
///
/// Tracks remote devices' ordinary open tabs without ever overwriting the local
/// machine's window layout (`docs/sync.md` §2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtherDevicesRegistry {
    snapshots: BTreeMap<DeviceId, DeviceTabSnapshot>,
}

impl OtherDevicesRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Update the registry with a snapshot from a paired peer.
    pub fn update_from_peer(
        &mut self,
        local_device: &DeviceId,
        peers: &PeerRegistry,
        snapshot: DeviceTabSnapshot,
    ) -> Result<(), SyncError> {
        if &snapshot.device_id == local_device {
            return Ok(());
        }
        peers.require_paired(&snapshot.device_id)?;
        TrustBoundaryFirewall::validate_open_tab_snapshot(&snapshot)?;
        let should_replace = self
            .snapshots
            .get(&snapshot.device_id)
            .is_none_or(|cur| snapshot.updated_at_ms >= cur.updated_at_ms);
        if should_replace {
            self.snapshots.insert(snapshot.device_id.clone(), snapshot);
        }
        Ok(())
    }

    /// Return all known remote devices' open-tab snapshots.
    #[must_use]
    pub fn all_remote_devices(&self) -> &BTreeMap<DeviceId, DeviceTabSnapshot> {
        &self.snapshots
    }

    /// Return open tabs for a specific remote device.
    #[must_use]
    pub fn tabs_on_device(&self, device_id: &DeviceId) -> Option<&[OpenTabEntry]> {
        self.snapshots.get(device_id).map(|s| s.tabs.as_slice())
    }

    /// Return open tabs belonging to `workspace_name` on `device_id`.
    #[must_use]
    pub fn workspace_tabs_on_device(
        &self,
        device_id: &DeviceId,
        workspace_name: &str,
    ) -> Vec<&OpenTabEntry> {
        self.snapshots
            .get(device_id)
            .map(|s| {
                s.tabs
                    .iter()
                    .filter(|t| t.workspace_name.as_deref() == Some(workspace_name))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Clean-URL cross-device tab transfer (`omasium sync send-tab <tab> --to <device>`).
///
/// Transfers ONLY the clean URL, title, and optional workspace target — NEVER
/// cookies, private tabs, or form drafts (`docs/sync.md` §2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendTabPacket {
    pub schema_version: u32,
    pub packet_id: String,
    pub from_device: DeviceId,
    pub to_device: DeviceId,
    pub url: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_workspace: Option<String>,
    pub sent_at_ms: u64,
    pub hlc: HlcTimestamp,
    pub sender_signature_b64: String,
}

impl SendTabPacket {
    /// Construct, firewall-validate, and Ed25519-sign a [`SendTabPacket`].
    #[allow(clippy::too_many_arguments)]
    pub fn create_signed(
        sender: &DeviceIdentity,
        to_device: DeviceId,
        packet_id: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
        target_workspace: Option<String>,
        is_private: bool,
        sent_at_ms: u64,
        hlc: HlcTimestamp,
    ) -> Result<Self, SyncError> {
        if is_private {
            return Err(SyncError::BoundaryViolation {
                tier: crate::boundary::TrustTier::TierC,
                kind: DataArtifactKind::PrivateTab.as_str().to_owned(),
                reason: "private tabs cannot be sent via send_tab".to_owned(),
            });
        }
        let url = url.into();
        let title = title.into();
        TrustBoundaryFirewall::validate_clean_url(&url, "send_tab.url")?;
        TrustBoundaryFirewall::validate_no_forbidden_markers(&title, "send_tab.title")?;
        if let Some(ref ws) = target_workspace {
            TrustBoundaryFirewall::validate_no_forbidden_markers(ws, "send_tab.target_workspace")?;
        }
        let mut packet = Self {
            schema_version: SYNC_SCHEMA_VERSION,
            packet_id: packet_id.into(),
            from_device: sender.device_id.clone(),
            to_device,
            url,
            title,
            target_workspace,
            sent_at_ms,
            hlc,
            sender_signature_b64: String::new(),
        };
        let sign_bytes = packet.signing_bytes();
        packet.sender_signature_b64 = sender.sign_b64(&sign_bytes);
        Ok(packet)
    }

    /// Verify recipient match, paired sender identity, Ed25519 signature, and
    /// clean-URL trust boundary rules.
    pub fn verify(
        &self,
        expected_recipient: &DeviceId,
        peers: &PeerRegistry,
    ) -> Result<(), SyncError> {
        if self.schema_version != SYNC_SCHEMA_VERSION {
            return Err(SyncError::InvalidOp(format!(
                "unsupported send_tab schema_version {}",
                self.schema_version
            )));
        }
        if &self.to_device != expected_recipient {
            return Err(SyncError::CryptoError(format!(
                "send_tab addressed to '{}', not '{expected_recipient}'",
                self.to_device
            )));
        }
        TrustBoundaryFirewall::validate_clean_url(&self.url, "send_tab.url")?;
        TrustBoundaryFirewall::validate_no_forbidden_markers(&self.title, "send_tab.title")?;
        if let Some(ref ws) = self.target_workspace {
            TrustBoundaryFirewall::validate_no_forbidden_markers(ws, "send_tab.target_workspace")?;
        }
        peers.verify_signature(
            &self.from_device,
            &self.signing_bytes(),
            &self.sender_signature_b64,
        )
    }

    fn signing_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(b"omasium-send-tab-v1");
        out.extend_from_slice(&self.schema_version.to_be_bytes());
        push_len_prefixed(&mut out, self.packet_id.as_bytes());
        push_len_prefixed(&mut out, self.from_device.as_str().as_bytes());
        push_len_prefixed(&mut out, self.to_device.as_str().as_bytes());
        push_len_prefixed(&mut out, self.url.as_bytes());
        push_len_prefixed(&mut out, self.title.as_bytes());
        push_len_prefixed(
            &mut out,
            self.target_workspace.as_deref().unwrap_or("").as_bytes(),
        );
        out.extend_from_slice(&self.sent_at_ms.to_be_bytes());
        push_len_prefixed(&mut out, self.hlc.to_canonical_string().as_bytes());
        out
    }
}

/// Convenience helper constructing a signed [`SendTabPacket`].
#[allow(clippy::too_many_arguments)]
pub fn send_tab(
    sender: &DeviceIdentity,
    peers: &PeerRegistry,
    to_device: DeviceId,
    packet_id: impl Into<String>,
    url: impl Into<String>,
    title: impl Into<String>,
    target_workspace: Option<String>,
    is_private: bool,
    sent_at_ms: u64,
    hlc: HlcTimestamp,
) -> Result<SendTabPacket, SyncError> {
    peers.require_paired(&to_device)?;
    SendTabPacket::create_signed(
        sender,
        to_device,
        packet_id,
        url,
        title,
        target_workspace,
        is_private,
        sent_at_ms,
        hlc,
    )
}

/// Request to pull clean non-private tabs and pins of a named workspace from a
/// paired peer (`omasium sync pull-workspace <workspace> --from <device>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullWorkspaceRequest {
    pub schema_version: u32,
    pub request_id: String,
    pub requester_device: DeviceId,
    pub source_device: DeviceId,
    pub workspace_name: String,
    pub requested_at_ms: u64,
    pub requester_signature_b64: String,
}

impl PullWorkspaceRequest {
    pub fn create_signed(
        requester: &DeviceIdentity,
        source_device: DeviceId,
        request_id: impl Into<String>,
        workspace_name: impl Into<String>,
        requested_at_ms: u64,
    ) -> Result<Self, SyncError> {
        let workspace_name = workspace_name.into();
        if workspace_name.trim().is_empty() {
            return Err(SyncError::InvalidOp(
                "workspace_name cannot be empty".to_owned(),
            ));
        }
        TrustBoundaryFirewall::validate_no_forbidden_markers(
            &workspace_name,
            "pull_workspace.workspace_name",
        )?;
        let mut req = Self {
            schema_version: SYNC_SCHEMA_VERSION,
            request_id: request_id.into(),
            requester_device: requester.device_id.clone(),
            source_device,
            workspace_name,
            requested_at_ms,
            requester_signature_b64: String::new(),
        };
        req.requester_signature_b64 = requester.sign_b64(&req.signing_bytes());
        Ok(req)
    }

    pub fn verify(
        &self,
        expected_source: &DeviceId,
        peers: &PeerRegistry,
    ) -> Result<(), SyncError> {
        if &self.source_device != expected_source {
            return Err(SyncError::CryptoError(format!(
                "pull_workspace targeted '{}', not '{expected_source}'",
                self.source_device
            )));
        }
        peers.verify_signature(
            &self.requester_device,
            &self.signing_bytes(),
            &self.requester_signature_b64,
        )
    }

    fn signing_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(96);
        out.extend_from_slice(b"omasium-pull-workspace-req-v1");
        out.extend_from_slice(&self.schema_version.to_be_bytes());
        push_len_prefixed(&mut out, self.request_id.as_bytes());
        push_len_prefixed(&mut out, self.requester_device.as_str().as_bytes());
        push_len_prefixed(&mut out, self.source_device.as_str().as_bytes());
        push_len_prefixed(&mut out, self.workspace_name.as_bytes());
        out.extend_from_slice(&self.requested_at_ms.to_be_bytes());
        out
    }
}

/// Clean non-private tabs & pins returned in response to a
/// [`PullWorkspaceRequest`] (omits Hyprland desktop mappings, private tabs, and
/// Tier-B/C data).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullWorkspaceResponse {
    pub schema_version: u32,
    pub request_id: String,
    pub source_device: DeviceId,
    pub requester_device: DeviceId,
    pub workspace_name: String,
    pub tabs: Vec<OpenTabEntry>,
    pub pins: Vec<SyncPin>,
    pub responded_at_ms: u64,
    pub source_signature_b64: String,
}

impl PullWorkspaceResponse {
    /// Fulfill a verified [`PullWorkspaceRequest`] from `source_state`.
    pub fn fulfill(
        source: &DeviceIdentity,
        peers: &PeerRegistry,
        request: &PullWorkspaceRequest,
        source_state: &SyncState,
        responded_at_ms: u64,
    ) -> Result<Self, SyncError> {
        request.verify(&source.device_id, peers)?;

        let tabs: Vec<OpenTabEntry> = source_state
            .workspace_tabs_on_device(&source.device_id, &request.workspace_name)
            .into_iter()
            .filter(|t| !t.is_private && !t.has_active_loans_or_grants)
            .cloned()
            .collect();

        // Collect workspace definition ID if present to also gather its pins.
        let workspaces = source_state.live_workspaces()?;
        let matched_ws = workspaces
            .iter()
            .find(|(_, ws)| ws.name == request.workspace_name);

        if matched_ws.is_none() && tabs.is_empty() {
            return Err(SyncError::WorkspaceNotFound {
                device: source.device_id.to_string(),
                workspace: request.workspace_name.clone(),
            });
        }

        let mut pins = Vec::new();
        if let Some((ws_id_str, _)) = matched_ws {
            for (_, pin) in source_state.live_pins()? {
                if let Some(omasium_store::snapshot::SavedScope::Workspace(ws_id)) = pin.scope
                    && ws_id.as_ulid().to_string() == *ws_id_str
                {
                    pins.push(pin);
                }
            }
        }

        let mut resp = Self {
            schema_version: SYNC_SCHEMA_VERSION,
            request_id: request.request_id.clone(),
            source_device: source.device_id.clone(),
            requester_device: request.requester_device.clone(),
            workspace_name: request.workspace_name.clone(),
            tabs,
            pins,
            responded_at_ms,
            source_signature_b64: String::new(),
        };
        resp.source_signature_b64 = source.sign_b64(&resp.signing_bytes()?);
        Ok(resp)
    }

    /// Verify response authenticity and clean-tab trust boundary invariants.
    pub fn verify(
        &self,
        expected_requester: &DeviceId,
        peers: &PeerRegistry,
    ) -> Result<(), SyncError> {
        if &self.requester_device != expected_requester {
            return Err(SyncError::CryptoError(format!(
                "pull_workspace response addressed to '{}', not '{expected_requester}'",
                self.requester_device
            )));
        }
        for tab in &self.tabs {
            if tab.is_private {
                return Err(SyncError::BoundaryViolation {
                    tier: crate::boundary::TrustTier::TierC,
                    kind: DataArtifactKind::PrivateTab.as_str().to_owned(),
                    reason: "private tab rejected in PullWorkspaceResponse".to_owned(),
                });
            }
            TrustBoundaryFirewall::validate_clean_url(&tab.url, "pull_workspace.tab.url")?;
        }
        peers.verify_signature(
            &self.source_device,
            &self.signing_bytes()?,
            &self.source_signature_b64,
        )
    }

    fn signing_bytes(&self) -> Result<Vec<u8>, SyncError> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(b"omasium-pull-workspace-resp-v1");
        out.extend_from_slice(&self.schema_version.to_be_bytes());
        push_len_prefixed(&mut out, self.request_id.as_bytes());
        push_len_prefixed(&mut out, self.source_device.as_str().as_bytes());
        push_len_prefixed(&mut out, self.requester_device.as_str().as_bytes());
        push_len_prefixed(&mut out, self.workspace_name.as_bytes());
        let tabs_json = serde_json::to_vec(&self.tabs)?;
        let pins_json = serde_json::to_vec(&self.pins)?;
        push_len_prefixed(&mut out, &tabs_json);
        push_len_prefixed(&mut out, &pins_json);
        out.extend_from_slice(&self.responded_at_ms.to_be_bytes());
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Headless Tailscale Relay (`omasium sync relay` on `pi` / `rz`)
// ---------------------------------------------------------------------------

/// Op-log segment stored on a [`HeadlessRelay`] (opaque ciphertext envelope).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelaySegment {
    pub cursor: u64,
    pub sender_device: DeviceId,
    pub received_at_ms: u64,
    pub envelope: EncryptedEnvelope,
}

/// Directed peer message queued in a [`HeadlessRelay`] mailbox for sleeping
/// laptops or offline devboxes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelayInboxPayload {
    SendTab(SendTabPacket),
    PullWorkspaceRequest(PullWorkspaceRequest),
    PullWorkspaceResponse(PullWorkspaceResponse),
    OpenTabsSnapshot(DeviceTabSnapshot),
    ProfileTransfer(ProfileTransferBundle),
}

/// Queued inbox item with monotonic per-recipient sequence ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredInboxMessage {
    pub message_id: u64,
    pub from_device: DeviceId,
    pub to_device: DeviceId,
    pub queued_at_ms: u64,
    pub payload: RelayInboxPayload,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RelayPersistentState {
    #[serde(default)]
    peers: PeerRegistry,
    next_segment_cursor: u64,
    next_inbox_id: u64,
    segments: Vec<RelaySegment>,
    inboxes: BTreeMap<DeviceId, Vec<StoredInboxMessage>>,
}

/// Headless Tailscale asynchronous relay (`omasium sync relay`, ~10 MiB RSS,
/// zero GPUI/CEF dependencies) designed for an always-on Raspberry Pi (`pi`)
/// or devbox (`rz`).
///
/// Only accepts traffic from explicitly paired tailnet devices and never holds
/// vault decryption keys.
#[derive(Debug)]
pub struct HeadlessRelay {
    identity: DeviceIdentity,
    state: RelayPersistentState,
    store_dir: Option<PathBuf>,
}

impl HeadlessRelay {
    /// Create an in-memory [`HeadlessRelay`].
    #[must_use]
    pub fn new(identity: DeviceIdentity) -> Self {
        Self {
            identity,
            state: RelayPersistentState::default(),
            store_dir: None,
        }
    }

    /// Create or reload a directory-backed [`HeadlessRelay`] (`--store <dir>`).
    pub fn open_dir(
        identity: DeviceIdentity,
        store_dir: impl AsRef<Path>,
    ) -> Result<Self, SyncError> {
        let dir = store_dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let state_path = dir.join("relay-state.json");
        let state = if state_path.exists() {
            let raw = fs::read(&state_path)?;
            serde_json::from_slice(&raw)?
        } else {
            RelayPersistentState::default()
        };
        Ok(Self {
            identity,
            state,
            store_dir: Some(dir),
        })
    }

    #[must_use]
    pub fn identity(&self) -> &DeviceIdentity {
        &self.identity
    }

    #[must_use]
    pub fn peers(&self) -> &PeerRegistry {
        &self.state.peers
    }

    pub fn peers_mut(&mut self) -> &mut PeerRegistry {
        &mut self.state.peers
    }

    /// Authorize a paired device on this relay via SAS verification.
    pub fn authorize_peer(
        &mut self,
        peer: PeerDescriptor,
        confirmed_sas: &str,
        paired_at_ms: u64,
    ) -> Result<PairedPeer, SyncError> {
        let paired =
            self.state
                .peers
                .pair_peer(&self.identity, peer, confirmed_sas, paired_at_ms)?;
        self.persist()?;
        Ok(paired)
    }

    /// Sign an [`EncryptedEnvelope`] for authenticated submission to a [`HeadlessRelay`].
    pub fn sign_envelope_upload(
        sender: &DeviceIdentity,
        envelope: &EncryptedEnvelope,
    ) -> Result<String, SyncError> {
        let bytes = envelope_upload_signing_bytes(envelope)?;
        Ok(sender.sign_b64(&bytes))
    }

    /// Push an opaque E2EE op-log segment from a paired device to the relay.
    pub fn push_segment(
        &mut self,
        envelope: EncryptedEnvelope,
        sender_signature_b64: &str,
        received_at_ms: u64,
    ) -> Result<u64, SyncError> {
        let sender = envelope.header.device_id.clone();
        let bytes = envelope_upload_signing_bytes(&envelope)?;
        self.state
            .peers
            .verify_signature(&sender, &bytes, sender_signature_b64)?;

        self.state.next_segment_cursor = self.state.next_segment_cursor.saturating_add(1);
        let cursor = self.state.next_segment_cursor;
        self.state.segments.push(RelaySegment {
            cursor,
            sender_device: sender,
            received_at_ms,
            envelope,
        });
        self.persist()?;
        Ok(cursor)
    }

    /// Pull opaque E2EE op-log segments after `after_cursor` for a paired device.
    pub fn pull_segments(
        &self,
        requester: &DeviceId,
        after_cursor: u64,
    ) -> Result<Vec<RelaySegment>, SyncError> {
        self.state.peers.require_paired(requester)?;
        Ok(self
            .state
            .segments
            .iter()
            .filter(|s| s.cursor > after_cursor)
            .cloned()
            .collect())
    }

    /// Enqueue a cross-device message (e.g. [`SendTabPacket`],
    /// [`PullWorkspaceRequest`], or [`ProfileTransferBundle`]) for a paired
    /// recipient (supports sleeping laptops).
    pub fn enqueue_inbox(
        &mut self,
        from_device: DeviceId,
        to_device: DeviceId,
        payload: RelayInboxPayload,
        queued_at_ms: u64,
    ) -> Result<u64, SyncError> {
        self.state.peers.require_paired(&from_device)?;
        self.state.peers.require_paired(&to_device)?;

        // Defense-in-depth validation for non-opaque messages.
        match &payload {
            RelayInboxPayload::SendTab(pkt) => {
                if pkt.from_device != from_device || pkt.to_device != to_device {
                    return Err(SyncError::CryptoError(
                        "send_tab routing mismatch with relay envelope".to_owned(),
                    ));
                }
                pkt.verify(&to_device, &self.state.peers)?;
            }
            RelayInboxPayload::PullWorkspaceRequest(req) => {
                if req.requester_device != from_device || req.source_device != to_device {
                    return Err(SyncError::CryptoError(
                        "pull_workspace request routing mismatch".to_owned(),
                    ));
                }
                req.verify(&to_device, &self.state.peers)?;
            }
            RelayInboxPayload::PullWorkspaceResponse(resp) => {
                if resp.source_device != from_device || resp.requester_device != to_device {
                    return Err(SyncError::CryptoError(
                        "pull_workspace response routing mismatch".to_owned(),
                    ));
                }
                resp.verify(&to_device, &self.state.peers)?;
            }
            RelayInboxPayload::OpenTabsSnapshot(snap) => {
                if snap.device_id != from_device {
                    return Err(SyncError::ForeignShardWrite {
                        local: from_device.to_string(),
                        target: snap.device_id.to_string(),
                    });
                }
                TrustBoundaryFirewall::validate_open_tab_snapshot(snap)?;
            }
            RelayInboxPayload::ProfileTransfer(bundle) => {
                if bundle.from_device != from_device || bundle.to_device != to_device {
                    return Err(SyncError::CryptoError(
                        "profile transfer routing mismatch".to_owned(),
                    ));
                }
                self.state.peers.verify_signature(
                    &bundle.from_device,
                    &bundle.signing_bytes(),
                    &bundle.sender_signature_b64,
                )?;
            }
        }

        self.state.next_inbox_id = self.state.next_inbox_id.saturating_add(1);
        let message_id = self.state.next_inbox_id;
        self.state
            .inboxes
            .entry(to_device.clone())
            .or_default()
            .push(StoredInboxMessage {
                message_id,
                from_device,
                to_device,
                queued_at_ms,
                payload,
            });
        self.persist()?;
        Ok(message_id)
    }

    /// Fetch pending inbox messages for `recipient` with `message_id > after_id`.
    pub fn fetch_inbox(
        &self,
        recipient: &DeviceId,
        after_id: u64,
    ) -> Result<Vec<StoredInboxMessage>, SyncError> {
        self.state.peers.require_paired(recipient)?;
        Ok(self
            .state
            .inboxes
            .get(recipient)
            .map(|list| {
                list.iter()
                    .filter(|m| m.message_id > after_id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Acknowledge and purge inbox messages up to `up_to_id` for `recipient`.
    pub fn ack_inbox(&mut self, recipient: &DeviceId, up_to_id: u64) -> Result<usize, SyncError> {
        self.state.peers.require_paired(recipient)?;
        let Some(list) = self.state.inboxes.get_mut(recipient) else {
            return Ok(0);
        };
        let before = list.len();
        list.retain(|m| m.message_id > up_to_id);
        let removed = before - list.len();
        if removed > 0 {
            self.persist()?;
        }
        Ok(removed)
    }

    fn persist(&self) -> Result<(), SyncError> {
        if let Some(ref dir) = self.store_dir {
            let bytes = serde_json::to_vec_pretty(&self.state)?;
            atomic_write_file(&dir.join("relay-state.json"), &bytes)?;
        }
        Ok(())
    }
}

fn envelope_upload_signing_bytes(envelope: &EncryptedEnvelope) -> Result<Vec<u8>, SyncError> {
    let canonical = serde_json::to_vec(envelope)?;
    let digest = sha256_hex(&canonical);
    let mut out = Vec::with_capacity(96);
    out.extend_from_slice(b"omasium-relay-segment-v1");
    push_len_prefixed(&mut out, envelope.header.device_id.as_str().as_bytes());
    out.extend_from_slice(&envelope.header.seq.to_be_bytes());
    push_len_prefixed(&mut out, digest.as_bytes());
    Ok(out)
}

// ---------------------------------------------------------------------------
// One-Time Encrypted ProfileTransferBundle (`omasium profile transfer`)
// ---------------------------------------------------------------------------

/// Single item packaged inside a one-time encrypted [`ProfileTransferBundle`].
///
/// May carry [`crate::boundary::TrustTier::TierA`] or
/// [`crate::boundary::TrustTier::TierB`] items (`Cookies`, `SiteStorage`,
/// `PasswordDb`, `ActiveSiteSignIn`), but NEVER [`crate::boundary::TrustTier::TierC`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileTransferItem {
    pub kind: DataArtifactKind,
    pub key: String,
    pub data: Vec<u8>,
}

/// Plaintext payload sealed inside a one-time [`ProfileTransferBundle`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileTransferPayload {
    pub profile_name: String,
    pub quiescent_source_verified: bool,
    pub dbsc_warning: String,
    pub items: Vec<ProfileTransferItem>,
}

/// Receiver-side registry of consumed single-use nonces preventing replay of
/// any one-time [`ProfileTransferBundle`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumedNonceRegistry {
    consumed: BTreeSet<String>,
}

impl ConsumedNonceRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_consumed(&self, nonce_key: &str) -> bool {
        self.consumed.contains(nonce_key)
    }

    pub fn mark_consumed(&mut self, nonce_key: String) {
        self.consumed.insert(nonce_key);
    }
}

/// Explicit, user-confirmed, short-lived, single-use AEAD-encrypted profile
/// bootstrap bundle (`omasium profile transfer <profile> --to <device>`).
///
/// The ONLY construct in `omasium-sync` permitted to transport Tier-B sign-in
/// artifacts (`Cookies`, `SiteStorage`, `PasswordDb`). Strictly refuses ALL
/// Tier-C data, enforces explicit expiry, single-use nonce anti-replay, and
/// mutual Ed25519 authentication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileTransferBundle {
    pub schema_version: u32,
    pub bundle_id: String,
    pub from_device: DeviceId,
    pub to_device: DeviceId,
    pub profile_name: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub dbsc_warning: String,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
    pub sender_signature_b64: String,
}

struct TransferKeyLen;
impl KeyType for TransferKeyLen {
    fn len(&self) -> usize {
        MASTER_KEY_LEN
    }
}

impl ProfileTransferBundle {
    /// Seal a one-time [`ProfileTransferBundle`] with an explicit short-lived
    /// pairing secret, random single-use 96-bit AEAD nonce, explicit expiry,
    /// and Ed25519 sender signature.
    #[allow(clippy::too_many_arguments)]
    pub fn seal(
        sender: &DeviceIdentity,
        peers: &PeerRegistry,
        to_device: DeviceId,
        bundle_id: impl Into<String>,
        profile_name: impl Into<String>,
        items: Vec<ProfileTransferItem>,
        quiescent_source_verified: bool,
        pairing_secret: &str,
        created_at_ms: u64,
        ttl_ms: u64,
        user_confirmed: bool,
    ) -> Result<Self, SyncError> {
        // Hard trust-boundary check: reject ALL Tier-C items even before confirmation check
        // so Tier-C violations always report BoundaryViolation, then enforce user_confirmed.
        for item in &items {
            TrustBoundaryFirewall::assert_profile_transfer_allowed(item.kind, true)?;
            TrustBoundaryFirewall::validate_no_tier_c_markers(&item.key, "profile_transfer.key")?;
        }
        if !user_confirmed {
            return Err(SyncError::TransferNotConfirmed);
        }
        peers.require_paired(&to_device)?;

        if pairing_secret.trim().is_empty() {
            return Err(SyncError::CryptoError(
                "one-time profile transfer requires a non-empty pairing secret".to_owned(),
            ));
        }
        if ttl_ms == 0 {
            return Err(SyncError::InvalidOp(
                "profile transfer ttl_ms must be > 0".to_owned(),
            ));
        }

        let bundle_id = bundle_id.into();
        let profile_name = profile_name.into();
        let expires_at_ms = created_at_ms.saturating_add(ttl_ms);

        let payload = ProfileTransferPayload {
            profile_name: profile_name.clone(),
            quiescent_source_verified,
            dbsc_warning: DEFAULT_DBSC_WARNING.to_owned(),
            items,
        };
        let plaintext = serde_json::to_vec(&payload)?;

        let mut salt = [0u8; TRANSFER_SALT_LEN];
        fill_random(&mut salt)?;
        let mut nonce = [0u8; AEAD_NONCE_LEN];
        fill_random(&mut nonce)?;

        let mut key_bytes = derive_transfer_key(
            pairing_secret,
            &salt,
            &bundle_id,
            &sender.device_id,
            &to_device,
        )?;
        let aad = transfer_aad(
            &bundle_id,
            &sender.device_id,
            &to_device,
            &profile_name,
            created_at_ms,
            expires_at_ms,
        );
        let ciphertext = aead_seal_raw(
            &key_bytes,
            CipherSuite::ChaCha20Poly1305,
            &nonce,
            &aad,
            &plaintext,
        );
        key_bytes.zeroize();
        let ciphertext = ciphertext?;

        let mut bundle = Self {
            schema_version: SYNC_SCHEMA_VERSION,
            bundle_id,
            from_device: sender.device_id.clone(),
            to_device,
            profile_name,
            created_at_ms,
            expires_at_ms,
            dbsc_warning: DEFAULT_DBSC_WARNING.to_owned(),
            salt_b64: B64.encode(salt),
            nonce_b64: B64.encode(nonce),
            ciphertext_b64: B64.encode(ciphertext),
            sender_signature_b64: String::new(),
        };
        bundle.sender_signature_b64 = sender.sign_b64(&bundle.signing_bytes());
        Ok(bundle)
    }

    /// Open, authenticate, and consume a one-time [`ProfileTransferBundle`].
    ///
    /// Enforces:
    /// 1. Explicit `user_confirmed == true` on the destination device.
    /// 2. Recipient device match (`self.to_device == *receiver_device`).
    /// 3. Explicit expiry check (`now_ms <= self.expires_at_ms`).
    /// 4. Paired sender Ed25519 signature verification.
    /// 5. Single-use nonce replay rejection via `consumed_nonces`.
    /// 6. HKDF-SHA256 + ChaCha20-Poly1305 AEAD decryption with full header AAD.
    /// 7. Post-decrypt Tier-C defense-in-depth inspection of every item.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &self,
        receiver_device: &DeviceId,
        peers: &PeerRegistry,
        pairing_secret: &str,
        now_ms: u64,
        user_confirmed: bool,
        consumed_nonces: &mut ConsumedNonceRegistry,
    ) -> Result<ProfileTransferPayload, SyncError> {
        if !user_confirmed {
            return Err(SyncError::TransferNotConfirmed);
        }
        if self.schema_version != SYNC_SCHEMA_VERSION {
            return Err(SyncError::InvalidOp(format!(
                "unsupported profile transfer schema_version {}",
                self.schema_version
            )));
        }
        if &self.to_device != receiver_device {
            return Err(SyncError::CryptoError(format!(
                "profile transfer addressed to '{}', not '{receiver_device}'",
                self.to_device
            )));
        }
        if now_ms > self.expires_at_ms {
            return Err(SyncError::BundleExpired {
                expires_at_ms: self.expires_at_ms,
                now_ms,
            });
        }
        peers.verify_signature(
            &self.from_device,
            &self.signing_bytes(),
            &self.sender_signature_b64,
        )?;

        let nonce_key = format!("{}:{}", self.from_device, self.nonce_b64);
        if consumed_nonces.is_consumed(&nonce_key) {
            return Err(SyncError::NonceReused(self.nonce_b64.clone()));
        }

        let salt = decode_b64_exact::<TRANSFER_SALT_LEN>(&self.salt_b64, "transfer.salt")?;
        let nonce = decode_b64_exact::<AEAD_NONCE_LEN>(&self.nonce_b64, "transfer.nonce")?;
        let ciphertext = B64
            .decode(&self.ciphertext_b64)
            .map_err(|e| SyncError::Base64(format!("transfer.ciphertext: {e}")))?;

        let mut key_bytes = derive_transfer_key(
            pairing_secret,
            &salt,
            &self.bundle_id,
            &self.from_device,
            &self.to_device,
        )?;
        let aad = transfer_aad(
            &self.bundle_id,
            &self.from_device,
            &self.to_device,
            &self.profile_name,
            self.created_at_ms,
            self.expires_at_ms,
        );
        let plain = aead_open_raw(
            &key_bytes,
            CipherSuite::ChaCha20Poly1305,
            &nonce,
            &aad,
            &ciphertext,
        );
        key_bytes.zeroize();
        let plain = plain?;

        let payload: ProfileTransferPayload = serde_json::from_slice(&plain)?;
        for item in &payload.items {
            TrustBoundaryFirewall::assert_profile_transfer_allowed(item.kind, user_confirmed)?;
            TrustBoundaryFirewall::validate_no_tier_c_markers(&item.key, "profile_transfer.key")?;
        }

        consumed_nonces.mark_consumed(nonce_key);
        Ok(payload)
    }

    pub(crate) fn signing_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(b"omasium-profile-transfer-sig-v1");
        out.extend_from_slice(&self.schema_version.to_be_bytes());
        push_len_prefixed(&mut out, self.bundle_id.as_bytes());
        push_len_prefixed(&mut out, self.from_device.as_str().as_bytes());
        push_len_prefixed(&mut out, self.to_device.as_str().as_bytes());
        push_len_prefixed(&mut out, self.profile_name.as_bytes());
        out.extend_from_slice(&self.created_at_ms.to_be_bytes());
        out.extend_from_slice(&self.expires_at_ms.to_be_bytes());
        push_len_prefixed(&mut out, self.salt_b64.as_bytes());
        push_len_prefixed(&mut out, self.nonce_b64.as_bytes());
        push_len_prefixed(&mut out, self.ciphertext_b64.as_bytes());
        out
    }
}

fn derive_transfer_key(
    pairing_secret: &str,
    salt: &[u8; TRANSFER_SALT_LEN],
    bundle_id: &str,
    from_device: &DeviceId,
    to_device: &DeviceId,
) -> Result<[u8; MASTER_KEY_LEN], SyncError> {
    let hkdf_salt = Salt::new(HKDF_SHA256, salt);
    let prk = hkdf_salt.extract(pairing_secret.as_bytes());

    let mut info = Vec::with_capacity(96);
    info.extend_from_slice(b"omasium-profile-transfer-key-v1");
    push_len_prefixed(&mut info, bundle_id.as_bytes());
    push_len_prefixed(&mut info, from_device.as_str().as_bytes());
    push_len_prefixed(&mut info, to_device.as_str().as_bytes());

    let info_slices = [info.as_slice()];
    let okm = prk.expand(&info_slices, TransferKeyLen).map_err(|_| {
        SyncError::CryptoError("HKDF expand failed for profile transfer".to_owned())
    })?;
    let mut key = [0u8; MASTER_KEY_LEN];
    okm.fill(&mut key)
        .map_err(|_| SyncError::CryptoError("HKDF fill failed for profile transfer".to_owned()))?;
    Ok(key)
}

fn transfer_aad(
    bundle_id: &str,
    from_device: &DeviceId,
    to_device: &DeviceId,
    profile_name: &str,
    created_at_ms: u64,
    expires_at_ms: u64,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(128);
    aad.extend_from_slice(b"omasium-profile-transfer-aad-v1");
    aad.extend_from_slice(&SYNC_SCHEMA_VERSION.to_be_bytes());
    push_len_prefixed(&mut aad, bundle_id.as_bytes());
    push_len_prefixed(&mut aad, from_device.as_str().as_bytes());
    push_len_prefixed(&mut aad, to_device.as_str().as_bytes());
    push_len_prefixed(&mut aad, profile_name.as_bytes());
    aad.extend_from_slice(&created_at_ms.to_be_bytes());
    aad.extend_from_slice(&expires_at_ms.to_be_bytes());
    aad
}
