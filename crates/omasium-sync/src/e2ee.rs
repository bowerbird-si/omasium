//! Mode 3 · Bowerbird Account Zero-Knowledge E2EE AEAD Envelope & Relay
//! (`docs/sync.md` §4 Mode 3).
//!
//! All op-log chunks, open-tab snapshots, and content-addressed blobs are
//! authenticated-encrypted client-side via `ring` (`HKDF-SHA256` per-envelope
//! subkey derivation + `ChaCha20-Poly1305` or `AES-256-GCM`) with canonical
//! length-prefixed AAD binding `(vault_id, device_id, seq, schema_version,
//! key_epoch, cipher_suite, payload_kind)`.
//!
//! The [`BowerbirdRelay`] holds **zero** cryptographic keys and only ever sees
//! opaque [`EncryptedEnvelope`] ciphertext and minimal routing metadata.

use crate::error::SyncError;
use crate::oplog::{DeviceId, SYNC_SCHEMA_VERSION, SyncOp, sha256_hex};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ring::aead::{AES_256_GCM, Aad, Algorithm, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, Salt};
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU32;
use zeroize::Zeroize;

/// Length in bytes of a 256-bit Sync Master Key.
pub const MASTER_KEY_LEN: usize = 32;
/// Length in bytes of the random per-envelope HKDF salt.
pub const ENVELOPE_SALT_LEN: usize = 16;
/// Length in bytes of the AEAD 96-bit nonce (ChaCha20-Poly1305 & AES-256-GCM).
pub const AEAD_NONCE_LEN: usize = 12;
/// Default PBKDF2-HMAC-SHA256 iteration count for passphrase key wrapping.
pub const DEFAULT_KDF_ITERATIONS: u32 = 100_000;

/// Supported AEAD cipher suites backed by `ring`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CipherSuite {
    #[default]
    ChaCha20Poly1305,
    Aes256Gcm,
}

impl CipherSuite {
    const fn ring_algorithm(self) -> &'static Algorithm {
        match self {
            Self::ChaCha20Poly1305 => &CHACHA20_POLY1305,
            Self::Aes256Gcm => &AES_256_GCM,
        }
    }

    const fn wire_tag(self) -> u8 {
        match self {
            Self::ChaCha20Poly1305 => 1,
            Self::Aes256Gcm => 2,
        }
    }
}

/// 256-bit vault Sync Master Key, automatically zeroized on drop and redacted
/// in `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct SyncMasterKey([u8; MASTER_KEY_LEN]);

impl SyncMasterKey {
    /// Generate a cryptographically secure random 256-bit master key.
    pub fn generate() -> Result<Self, SyncError> {
        let mut bytes = [0u8; MASTER_KEY_LEN];
        fill_random(&mut bytes)?;
        Ok(Self(bytes))
    }

    /// Construct from raw 32 bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; MASTER_KEY_LEN]) -> Self {
        Self(bytes)
    }

    /// Borrow the raw 32-byte key material.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; MASTER_KEY_LEN] {
        &self.0
    }

    /// Encode as a checksummed human-transcribable recovery string
    /// (`omasium-rk1-<64-hex-key>-<8-hex-checksum>`).
    #[must_use]
    pub fn to_recovery_string(&self) -> String {
        let key_hex = hex::encode(self.0);
        let check = &sha256_hex(&self.0)[..8];
        format!("omasium-rk1-{key_hex}-{check}")
    }

    /// Parse and verify a checksummed recovery string.
    pub fn from_recovery_string(s: &str) -> Result<Self, SyncError> {
        let rest = s
            .trim()
            .strip_prefix("omasium-rk1-")
            .ok_or_else(|| SyncError::CryptoError("invalid recovery key prefix".to_owned()))?;
        let (key_hex, check) = rest
            .split_once('-')
            .ok_or_else(|| SyncError::CryptoError("missing recovery key checksum".to_owned()))?;
        let raw = hex::decode(key_hex)
            .map_err(|e| SyncError::CryptoError(format!("invalid recovery key hex: {e}")))?;
        if raw.len() != MASTER_KEY_LEN {
            return Err(SyncError::CryptoError(format!(
                "expected {MASTER_KEY_LEN} key bytes, got {}",
                raw.len()
            )));
        }
        let expected_check = &sha256_hex(&raw)[..8];
        if !constant_time_eq(check.as_bytes(), expected_check.as_bytes()) {
            return Err(SyncError::CryptoError(
                "recovery key checksum mismatch".to_owned(),
            ));
        }
        let mut arr = [0u8; MASTER_KEY_LEN];
        arr.copy_from_slice(&raw);
        Ok(Self(arr))
    }
}

impl Drop for SyncMasterKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for SyncMasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SyncMasterKey([REDACTED])")
    }
}

/// Passphrase-wrapped [`SyncMasterKey`] safe to store in a recovery blob or
/// local keystore.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedMasterKey {
    pub schema_version: u32,
    pub vault_id: String,
    pub kdf_iterations: u32,
    pub cipher_suite: CipherSuite,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

/// Wrap `master_key` using PBKDF2-HMAC-SHA256 + AEAD with AAD binding
/// `(vault_id, kdf_iterations, cipher_suite)`.
pub fn wrap_master_key(
    vault_id: &str,
    master_key: &SyncMasterKey,
    passphrase: &str,
    cipher_suite: CipherSuite,
    kdf_iterations: u32,
) -> Result<WrappedMasterKey, SyncError> {
    if passphrase.is_empty() {
        return Err(SyncError::CryptoError(
            "wrapping passphrase cannot be empty".to_owned(),
        ));
    }
    let iters = NonZeroU32::new(kdf_iterations)
        .ok_or_else(|| SyncError::CryptoError("kdf_iterations must be >= 1".to_owned()))?;

    let mut salt = [0u8; ENVELOPE_SALT_LEN];
    fill_random(&mut salt)?;
    let mut nonce_bytes = [0u8; AEAD_NONCE_LEN];
    fill_random(&mut nonce_bytes)?;

    let mut kek = [0u8; MASTER_KEY_LEN];
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        passphrase.as_bytes(),
        &mut kek,
    );

    let aad = build_wrap_aad(vault_id, kdf_iterations, cipher_suite);
    let ciphertext = aead_seal_raw(
        &kek,
        cipher_suite,
        &nonce_bytes,
        &aad,
        master_key.as_bytes(),
    );
    kek.zeroize();
    let ciphertext = ciphertext?;

    Ok(WrappedMasterKey {
        schema_version: SYNC_SCHEMA_VERSION,
        vault_id: vault_id.to_owned(),
        kdf_iterations,
        cipher_suite,
        salt_b64: B64.encode(salt),
        nonce_b64: B64.encode(nonce_bytes),
        ciphertext_b64: B64.encode(ciphertext),
    })
}

/// Unwrap a [`WrappedMasterKey`] with the owner's recovery passphrase.
pub fn unwrap_master_key(
    wrapped: &WrappedMasterKey,
    passphrase: &str,
) -> Result<SyncMasterKey, SyncError> {
    if wrapped.schema_version != SYNC_SCHEMA_VERSION {
        return Err(SyncError::CryptoError(format!(
            "unsupported wrapped key schema_version {}",
            wrapped.schema_version
        )));
    }
    let iters = NonZeroU32::new(wrapped.kdf_iterations)
        .ok_or_else(|| SyncError::CryptoError("kdf_iterations must be >= 1".to_owned()))?;
    let salt = decode_b64_exact::<ENVELOPE_SALT_LEN>(&wrapped.salt_b64, "salt")?;
    let nonce_bytes = decode_b64_exact::<AEAD_NONCE_LEN>(&wrapped.nonce_b64, "nonce")?;
    let ciphertext = B64
        .decode(&wrapped.ciphertext_b64)
        .map_err(|e| SyncError::Base64(e.to_string()))?;

    let mut kek = [0u8; MASTER_KEY_LEN];
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        passphrase.as_bytes(),
        &mut kek,
    );

    let aad = build_wrap_aad(
        &wrapped.vault_id,
        wrapped.kdf_iterations,
        wrapped.cipher_suite,
    );
    let plain = aead_open_raw(&kek, wrapped.cipher_suite, &nonce_bytes, &aad, &ciphertext);
    kek.zeroize();
    let mut plain = plain?;

    if plain.len() != MASTER_KEY_LEN {
        plain.zeroize();
        return Err(SyncError::CryptoError(
            "unwrapped master key has invalid length".to_owned(),
        ));
    }
    let mut arr = [0u8; MASTER_KEY_LEN];
    arr.copy_from_slice(&plain);
    plain.zeroize();
    Ok(SyncMasterKey(arr))
}

fn build_wrap_aad(vault_id: &str, kdf_iterations: u32, cipher_suite: CipherSuite) -> Vec<u8> {
    let mut out = Vec::with_capacity(48 + vault_id.len());
    out.extend_from_slice(b"omasium-master-key-wrap-v1");
    push_len_prefixed(&mut out, vault_id.as_bytes());
    out.extend_from_slice(&kdf_iterations.to_be_bytes());
    out.push(cipher_suite.wire_tag());
    out
}

/// Client-side vault keyring supporting monotonic key-rotation epochs.
///
/// Historical epoch keys are retained so previously written envelopes remain
/// decryptable while every new write uses the active rotated epoch.
#[derive(Clone, Debug)]
pub struct KeyRing {
    vault_id: String,
    current_epoch: u32,
    cipher_suite: CipherSuite,
    keys: BTreeMap<u32, SyncMasterKey>,
}

impl KeyRing {
    /// Create a new [`KeyRing`] at epoch `1` with `initial_key`.
    pub fn new(
        vault_id: impl Into<String>,
        initial_key: SyncMasterKey,
        cipher_suite: CipherSuite,
    ) -> Result<Self, SyncError> {
        let vault_id = vault_id.into();
        if vault_id.trim().is_empty() {
            return Err(SyncError::CryptoError(
                "vault_id cannot be empty".to_owned(),
            ));
        }
        let mut keys = BTreeMap::new();
        keys.insert(1, initial_key);
        Ok(Self {
            vault_id,
            current_epoch: 1,
            cipher_suite,
            keys,
        })
    }

    #[must_use]
    pub fn vault_id(&self) -> &str {
        &self.vault_id
    }

    #[must_use]
    pub const fn current_epoch(&self) -> u32 {
        self.current_epoch
    }

    #[must_use]
    pub const fn cipher_suite(&self) -> CipherSuite {
        self.cipher_suite
    }

    /// Borrow the master key for `epoch`, if present in this keyring.
    #[must_use]
    pub fn key_for_epoch(&self, epoch: u32) -> Option<&SyncMasterKey> {
        self.keys.get(&epoch)
    }

    /// Rotate to `current_epoch + 1` using a caller-provided [`SyncMasterKey`].
    pub fn rotate(&mut self, next_key: SyncMasterKey) -> u32 {
        let next_epoch = self.current_epoch.saturating_add(1);
        self.keys.insert(next_epoch, next_key);
        self.current_epoch = next_epoch;
        next_epoch
    }

    /// Generate a fresh random 256-bit key and rotate to `current_epoch + 1`.
    pub fn rotate_random(&mut self) -> Result<u32, SyncError> {
        let next_key = SyncMasterKey::generate()?;
        Ok(self.rotate(next_key))
    }

    /// Install a rotated key received from a trusted paired peer for `epoch`.
    pub fn install_epoch_key(&mut self, epoch: u32, key: SyncMasterKey) -> Result<(), SyncError> {
        if epoch == 0 {
            return Err(SyncError::CryptoError("key epoch must be >= 1".to_owned()));
        }
        self.keys.insert(epoch, key);
        if epoch > self.current_epoch {
            self.current_epoch = epoch;
        }
        Ok(())
    }
}

/// Kind of opaque payload wrapped inside an [`EncryptedEnvelope`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvelopePayloadKind {
    OpBatch,
    TabSnapshot,
    ContentBlob,
    PeerPacket,
}

impl EnvelopePayloadKind {
    const fn wire_tag(self) -> u8 {
        match self {
            Self::OpBatch => 1,
            Self::TabSnapshot => 2,
            Self::ContentBlob => 3,
            Self::PeerPacket => 4,
        }
    }
}

/// Unencrypted routing metadata visible to the untrusted relay server.
///
/// Every field is cryptographically authenticated via AEAD AAD so modifying
/// any header field causes decryption to fail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvelopeHeader {
    pub schema_version: u32,
    pub vault_id: String,
    pub device_id: DeviceId,
    pub seq: u64,
    pub key_epoch: u32,
    pub cipher_suite: CipherSuite,
    pub payload_kind: EnvelopePayloadKind,
}

impl EnvelopeHeader {
    /// Canonical length-prefixed AAD bytes binding `(vault_id, device_id, seq,
    /// schema_version, key_epoch, cipher_suite, payload_kind)`.
    #[must_use]
    pub fn canonical_aad(&self) -> Vec<u8> {
        let mut aad = Vec::with_capacity(64 + self.vault_id.len() + self.device_id.as_str().len());
        aad.extend_from_slice(b"omasium-e2ee-aad-v1");
        aad.extend_from_slice(&self.schema_version.to_be_bytes());
        push_len_prefixed(&mut aad, self.vault_id.as_bytes());
        push_len_prefixed(&mut aad, self.device_id.as_str().as_bytes());
        aad.extend_from_slice(&self.seq.to_be_bytes());
        aad.extend_from_slice(&self.key_epoch.to_be_bytes());
        aad.push(self.cipher_suite.wire_tag());
        aad.push(self.payload_kind.wire_tag());
        aad
    }
}

/// Zero-knowledge encrypted wire envelope stored and relayed by untrusted
/// servers (`sync.bowerbird.si`, self-hosted relays, or headless Tailscale relays).
///
/// Contains **zero** plaintext URLs, titles, bookmark tags, or notes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedEnvelope {
    pub header: EnvelopeHeader,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

impl EncryptedEnvelope {
    /// Seal arbitrary plaintext bytes using HKDF-SHA256 subkey derivation +
    /// AEAD under `keyring`'s current key epoch.
    pub fn seal_bytes(
        keyring: &KeyRing,
        device_id: DeviceId,
        seq: u64,
        payload_kind: EnvelopePayloadKind,
        plaintext: &[u8],
    ) -> Result<Self, SyncError> {
        let epoch = keyring.current_epoch();
        let master = keyring.key_for_epoch(epoch).ok_or_else(|| {
            SyncError::CryptoError(format!("missing master key for epoch {epoch}"))
        })?;
        let header = EnvelopeHeader {
            schema_version: SYNC_SCHEMA_VERSION,
            vault_id: keyring.vault_id().to_owned(),
            device_id,
            seq,
            key_epoch: epoch,
            cipher_suite: keyring.cipher_suite(),
            payload_kind,
        };

        let mut salt = [0u8; ENVELOPE_SALT_LEN];
        fill_random(&mut salt)?;
        let mut nonce_bytes = [0u8; AEAD_NONCE_LEN];
        fill_random(&mut nonce_bytes)?;

        let unbound = derive_envelope_subkey(master, &salt, &header)?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let aad_bytes = header.canonical_aad();

        let mut in_out = plaintext.to_vec();
        key.seal_in_place_append_tag(nonce, Aad::from(&aad_bytes), &mut in_out)
            .map_err(|_| SyncError::CryptoError("AEAD seal failed".to_owned()))?;

        Ok(Self {
            header,
            salt_b64: B64.encode(salt),
            nonce_b64: B64.encode(nonce_bytes),
            ciphertext_b64: B64.encode(in_out),
        })
    }

    /// Decrypt and authenticate this envelope using `keyring`.
    ///
    /// Rejects tampered ciphertext, tampered nonces/salts, tampered header AAD
    /// fields (`vault_id`, `device_id`, `seq`, `schema_version`, `key_epoch`,
    /// `cipher_suite`, `payload_kind`), wrong vault ID, or missing epoch key.
    pub fn open_bytes(&self, keyring: &KeyRing) -> Result<Vec<u8>, SyncError> {
        if self.header.schema_version != SYNC_SCHEMA_VERSION {
            return Err(SyncError::CryptoError(format!(
                "unsupported envelope schema_version {}",
                self.header.schema_version
            )));
        }
        if self.header.vault_id != keyring.vault_id() {
            return Err(SyncError::CryptoError(format!(
                "envelope vault_id '{}' does not match keyring '{}'",
                self.header.vault_id,
                keyring.vault_id()
            )));
        }
        let master = keyring
            .key_for_epoch(self.header.key_epoch)
            .ok_or_else(|| {
                SyncError::CryptoError(format!(
                    "keyring lacks master key for rotated epoch {}",
                    self.header.key_epoch
                ))
            })?;

        let salt = decode_b64_exact::<ENVELOPE_SALT_LEN>(&self.salt_b64, "salt")?;
        let nonce_bytes = decode_b64_exact::<AEAD_NONCE_LEN>(&self.nonce_b64, "nonce")?;
        let mut in_out = B64
            .decode(&self.ciphertext_b64)
            .map_err(|e| SyncError::Base64(e.to_string()))?;

        let unbound = derive_envelope_subkey(master, &salt, &self.header)?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let aad_bytes = self.header.canonical_aad();

        let plain = key
            .open_in_place(nonce, Aad::from(&aad_bytes), &mut in_out)
            .map_err(|_| {
                SyncError::CryptoError(
                    "AEAD authentication failed (wrong key or tampered payload/AAD)".to_owned(),
                )
            })?;
        Ok(plain.to_vec())
    }

    /// Validate all [`SyncOp`]s through the trust boundary firewall and seal
    /// them into an [`EncryptedEnvelope`].
    pub fn seal_ops(
        keyring: &KeyRing,
        device_id: DeviceId,
        seq: u64,
        ops: &[SyncOp],
    ) -> Result<Self, SyncError> {
        for op in ops {
            op.validate()?;
        }
        let plaintext = serde_json::to_vec(ops)?;
        Self::seal_bytes(
            keyring,
            device_id,
            seq,
            EnvelopePayloadKind::OpBatch,
            &plaintext,
        )
    }

    /// Decrypt an [`EncryptedEnvelope`] containing a batch of [`SyncOp`]s and
    /// re-validate every op through the trust boundary firewall.
    pub fn open_ops(&self, keyring: &KeyRing) -> Result<Vec<SyncOp>, SyncError> {
        if self.header.payload_kind != EnvelopePayloadKind::OpBatch {
            return Err(SyncError::CryptoError(format!(
                "expected OpBatch envelope, got {:?}",
                self.header.payload_kind
            )));
        }
        let plaintext = self.open_bytes(keyring)?;
        let ops: Vec<SyncOp> = serde_json::from_slice(&plaintext)?;
        for op in &ops {
            op.validate()?;
        }
        Ok(ops)
    }
}

/// Derive a per-envelope AEAD [`UnboundKey`] via `HKDF-SHA256` from the vault
/// master key, random per-envelope salt, and domain-separated header context.
fn derive_envelope_subkey(
    master: &SyncMasterKey,
    salt: &[u8; ENVELOPE_SALT_LEN],
    header: &EnvelopeHeader,
) -> Result<UnboundKey, SyncError> {
    let hkdf_salt = Salt::new(HKDF_SHA256, salt);
    let prk = hkdf_salt.extract(master.as_bytes());

    let mut info = Vec::with_capacity(64 + header.vault_id.len() + header.device_id.as_str().len());
    info.extend_from_slice(b"omasium-sync-subkey-v1");
    push_len_prefixed(&mut info, header.vault_id.as_bytes());
    push_len_prefixed(&mut info, header.device_id.as_str().as_bytes());
    info.extend_from_slice(&header.key_epoch.to_be_bytes());
    info.push(header.cipher_suite.wire_tag());

    let info_slices = [info.as_slice()];
    let okm = prk
        .expand(&info_slices, header.cipher_suite.ring_algorithm())
        .map_err(|_| SyncError::CryptoError("HKDF-SHA256 expand failed".to_owned()))?;
    Ok(UnboundKey::from(okm))
}

/// Passphrase-encrypted byte blob using PBKDF2-HMAC-SHA256 + AEAD (reused by
/// Mode 1 encrypted export/import bundles).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassphraseCiphertext {
    pub kdf_iterations: u32,
    pub cipher_suite: CipherSuite,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

/// Encrypt `plaintext` under `passphrase` with caller-provided `aad`.
pub fn seal_with_passphrase(
    passphrase: &str,
    aad: &[u8],
    plaintext: &[u8],
    cipher_suite: CipherSuite,
    kdf_iterations: u32,
) -> Result<PassphraseCiphertext, SyncError> {
    if passphrase.is_empty() {
        return Err(SyncError::CryptoError(
            "passphrase cannot be empty".to_owned(),
        ));
    }
    let iters = NonZeroU32::new(kdf_iterations)
        .ok_or_else(|| SyncError::CryptoError("kdf_iterations must be >= 1".to_owned()))?;
    let mut salt = [0u8; ENVELOPE_SALT_LEN];
    fill_random(&mut salt)?;
    let mut nonce_bytes = [0u8; AEAD_NONCE_LEN];
    fill_random(&mut nonce_bytes)?;

    let mut key_bytes = [0u8; MASTER_KEY_LEN];
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        passphrase.as_bytes(),
        &mut key_bytes,
    );
    let ct = aead_seal_raw(&key_bytes, cipher_suite, &nonce_bytes, aad, plaintext);
    key_bytes.zeroize();
    let ct = ct?;

    Ok(PassphraseCiphertext {
        kdf_iterations,
        cipher_suite,
        salt_b64: B64.encode(salt),
        nonce_b64: B64.encode(nonce_bytes),
        ciphertext_b64: B64.encode(ct),
    })
}

/// Decrypt a [`PassphraseCiphertext`] with `passphrase` and `aad`.
pub fn open_with_passphrase(
    blob: &PassphraseCiphertext,
    passphrase: &str,
    aad: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let iters = NonZeroU32::new(blob.kdf_iterations)
        .ok_or_else(|| SyncError::CryptoError("kdf_iterations must be >= 1".to_owned()))?;
    let salt = decode_b64_exact::<ENVELOPE_SALT_LEN>(&blob.salt_b64, "salt")?;
    let nonce_bytes = decode_b64_exact::<AEAD_NONCE_LEN>(&blob.nonce_b64, "nonce")?;
    let ciphertext = B64
        .decode(&blob.ciphertext_b64)
        .map_err(|e| SyncError::Base64(e.to_string()))?;

    let mut key_bytes = [0u8; MASTER_KEY_LEN];
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        passphrase.as_bytes(),
        &mut key_bytes,
    );
    let plain = aead_open_raw(
        &key_bytes,
        blob.cipher_suite,
        &nonce_bytes,
        aad,
        &ciphertext,
    );
    key_bytes.zeroize();
    plain
}

/// Low-level AEAD seal helper shared by E2EE, passphrase bundles, and one-time
/// profile transfers.
pub(crate) fn aead_seal_raw(
    key_bytes: &[u8; MASTER_KEY_LEN],
    cipher_suite: CipherSuite,
    nonce_bytes: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let unbound = UnboundKey::new(cipher_suite.ring_algorithm(), key_bytes)
        .map_err(|_| SyncError::CryptoError("invalid AEAD key".to_owned()))?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(*nonce_bytes);
    let mut in_out = plaintext.to_vec();
    key.seal_in_place_append_tag(nonce, Aad::from(aad), &mut in_out)
        .map_err(|_| SyncError::CryptoError("AEAD seal failed".to_owned()))?;
    Ok(in_out)
}

/// Low-level AEAD open helper shared by E2EE, passphrase bundles, and one-time
/// profile transfers.
pub(crate) fn aead_open_raw(
    key_bytes: &[u8; MASTER_KEY_LEN],
    cipher_suite: CipherSuite,
    nonce_bytes: &[u8; AEAD_NONCE_LEN],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, SyncError> {
    let unbound = UnboundKey::new(cipher_suite.ring_algorithm(), key_bytes)
        .map_err(|_| SyncError::CryptoError("invalid AEAD key".to_owned()))?;
    let key = LessSafeKey::new(unbound);
    let nonce = Nonce::assume_unique_for_key(*nonce_bytes);
    let mut in_out = ciphertext.to_vec();
    let plain = key
        .open_in_place(nonce, Aad::from(aad), &mut in_out)
        .map_err(|_| {
            SyncError::CryptoError(
                "AEAD open failed (wrong key or tampered ciphertext/AAD)".to_owned(),
            )
        })?;
    Ok(plain.to_vec())
}

pub(crate) fn fill_random(buf: &mut [u8]) -> Result<(), SyncError> {
    let rng = SystemRandom::new();
    rng.fill(buf)
        .map_err(|_| SyncError::CryptoError("CSPRNG failure".to_owned()))
}

pub(crate) fn push_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
}

pub(crate) fn decode_b64_exact<const N: usize>(
    b64: &str,
    label: &str,
) -> Result<[u8; N], SyncError> {
    let raw = B64
        .decode(b64)
        .map_err(|e| SyncError::Base64(format!("{label}: {e}")))?;
    if raw.len() != N {
        return Err(SyncError::CryptoError(format!(
            "invalid {label} length: expected {N}, got {}",
            raw.len()
        )));
    }
    let mut arr = [0u8; N];
    arr.copy_from_slice(&raw);
    Ok(arr)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Zero-Knowledge Bowerbird Cloud / Self-Hosted Relay (`docs/sync.md` §4 Mode 3)
// ---------------------------------------------------------------------------

/// Envelope stored on a zero-knowledge [`BowerbirdRelay`] with monotonic cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRelayEnvelope {
    pub cursor: u64,
    pub received_at_ms: u64,
    pub envelope: EncryptedEnvelope,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RelayVaultBucket {
    next_cursor: u64,
    active_devices: BTreeMap<DeviceId, u64>,
    revoked_devices: BTreeSet<DeviceId>,
    envelopes: Vec<StoredRelayEnvelope>,
}

/// Zero-knowledge E2EE Bowerbird relay server model (`sync.bowerbird.si` or
/// self-hosted).
///
/// Structurally holds **no cryptographic keys** — only opaque
/// [`EncryptedEnvelope`] ciphertext, byte counts, device registry, and
/// monotonic sequence cursors.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BowerbirdRelay {
    vaults: BTreeMap<String, RelayVaultBucket>,
}

impl BowerbirdRelay {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a device under `vault_id`.
    pub fn register_device(
        &mut self,
        vault_id: &str,
        device_id: DeviceId,
        registered_at_ms: u64,
    ) -> Result<(), SyncError> {
        let bucket = self.vaults.entry(vault_id.to_owned()).or_default();
        if bucket.revoked_devices.contains(&device_id) {
            return Err(SyncError::UnpairedPeer(format!(
                "device '{device_id}' was revoked from vault '{vault_id}'"
            )));
        }
        bucket.active_devices.insert(device_id, registered_at_ms);
        Ok(())
    }

    /// Revoke a lost or compromised device from `vault_id`.
    pub fn revoke_device(&mut self, vault_id: &str, device_id: &DeviceId) -> bool {
        let Some(bucket) = self.vaults.get_mut(vault_id) else {
            return false;
        };
        let existed = bucket.active_devices.remove(device_id).is_some();
        bucket.revoked_devices.insert(device_id.clone());
        existed
    }

    /// List currently active (non-revoked) devices in `vault_id`.
    #[must_use]
    pub fn list_devices(&self, vault_id: &str) -> Vec<DeviceId> {
        self.vaults
            .get(vault_id)
            .map(|b| b.active_devices.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Push an opaque [`EncryptedEnvelope`] to the relay and assign a monotonic
    /// sequence cursor.
    pub fn push_envelope(
        &mut self,
        envelope: EncryptedEnvelope,
        received_at_ms: u64,
    ) -> Result<u64, SyncError> {
        let vault_id = envelope.header.vault_id.clone();
        let sender = envelope.header.device_id.clone();
        let bucket = self.vaults.entry(vault_id.clone()).or_default();
        if bucket.revoked_devices.contains(&sender) {
            return Err(SyncError::UnpairedPeer(format!(
                "revoked device '{sender}' denied push to vault '{vault_id}'"
            )));
        }
        bucket
            .active_devices
            .entry(sender)
            .or_insert(received_at_ms);
        bucket.next_cursor = bucket.next_cursor.saturating_add(1);
        let cursor = bucket.next_cursor;
        bucket.envelopes.push(StoredRelayEnvelope {
            cursor,
            received_at_ms,
            envelope,
        });
        Ok(cursor)
    }

    /// Pull all opaque envelopes for `vault_id` with `cursor > after_cursor`.
    pub fn pull_envelopes(
        &self,
        vault_id: &str,
        requester: &DeviceId,
        after_cursor: u64,
    ) -> Result<Vec<StoredRelayEnvelope>, SyncError> {
        let Some(bucket) = self.vaults.get(vault_id) else {
            return Ok(Vec::new());
        };
        if bucket.revoked_devices.contains(requester) {
            return Err(SyncError::UnpairedPeer(format!(
                "revoked device '{requester}' denied pull from vault '{vault_id}'"
            )));
        }
        Ok(bucket
            .envelopes
            .iter()
            .filter(|e| e.cursor > after_cursor)
            .cloned()
            .collect())
    }

    /// Delete all remote ciphertext stored for `vault_id` (`omasium sync wipe-remote`).
    pub fn wipe_remote(&mut self, vault_id: &str) -> usize {
        self.vaults
            .remove(vault_id)
            .map(|b| b.envelopes.len())
            .unwrap_or(0)
    }

    /// Total stored opaque envelopes for `vault_id`.
    #[must_use]
    pub fn envelope_count(&self, vault_id: &str) -> usize {
        self.vaults
            .get(vault_id)
            .map(|b| b.envelopes.len())
            .unwrap_or(0)
    }

    /// Serialize the entire raw server storage for `vault_id` as JSON so audit
    /// tests can verify zero plaintext ever reaches the relay.
    pub fn dump_raw_vault_wire_json(&self, vault_id: &str) -> Result<String, SyncError> {
        match self.vaults.get(vault_id) {
            Some(bucket) => Ok(serde_json::to_string(bucket)?),
            None => Ok("{}".to_owned()),
        }
    }
}

/// Client handle for syncing with a [`BowerbirdRelay`] under a local [`KeyRing`].
#[derive(Clone, Debug)]
pub struct BowerbirdClient {
    pub endpoint: String,
    pub device_id: DeviceId,
    pub keyring: KeyRing,
    pub last_cursor: u64,
    next_envelope_seq: u64,
}

impl BowerbirdClient {
    #[must_use]
    pub fn new(endpoint: impl Into<String>, device_id: DeviceId, keyring: KeyRing) -> Self {
        Self {
            endpoint: endpoint.into(),
            device_id,
            keyring,
            last_cursor: 0,
            next_envelope_seq: 0,
        }
    }

    /// Encrypt and push a batch of [`SyncOp`]s to `relay`.
    pub fn push_ops(
        &mut self,
        relay: &mut BowerbirdRelay,
        ops: &[SyncOp],
        now_ms: u64,
    ) -> Result<Option<u64>, SyncError> {
        if ops.is_empty() {
            return Ok(None);
        }
        self.next_envelope_seq = self.next_envelope_seq.saturating_add(1);
        let env = EncryptedEnvelope::seal_ops(
            &self.keyring,
            self.device_id.clone(),
            self.next_envelope_seq,
            ops,
        )?;
        let cursor = relay.push_envelope(env, now_ms)?;
        Ok(Some(cursor))
    }

    /// Pull new encrypted envelopes since `self.last_cursor`, decrypt with
    /// `self.keyring`, and return validated [`SyncOp`]s.
    pub fn pull_ops(&mut self, relay: &BowerbirdRelay) -> Result<Vec<SyncOp>, SyncError> {
        let stored =
            relay.pull_envelopes(self.keyring.vault_id(), &self.device_id, self.last_cursor)?;
        let mut ops = Vec::new();
        for item in stored {
            let batch = item.envelope.open_ops(&self.keyring)?;
            ops.extend(batch);
            if item.cursor > self.last_cursor {
                self.last_cursor = item.cursor;
            }
        }
        Ok(ops)
    }

    /// Revoke a lost/compromised device on `relay` and rotate the local vault
    /// keyring to `epoch + 1` so future writes cannot be decrypted by the
    /// revoked device.
    pub fn revoke_device_and_rotate(
        &mut self,
        relay: &mut BowerbirdRelay,
        revoked_device: &DeviceId,
    ) -> Result<u32, SyncError> {
        let _ = relay.revoke_device(self.keyring.vault_id(), revoked_device);
        self.keyring.rotate_random()
    }

    /// Delete all remote ciphertext for this vault (`omasium sync wipe-remote`).
    pub fn wipe_remote(&mut self, relay: &mut BowerbirdRelay) -> usize {
        self.last_cursor = 0;
        relay.wipe_remote(self.keyring.vault_id())
    }
}
