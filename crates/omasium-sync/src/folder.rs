//! Mode 1 · Manual / Folder / Git Transport (`docs/sync.md` §4 Mode 1).
//!
//! Zero Git / Syncthing merge-conflict design:
//! - Each device appends ONLY to its own JSONL op-log shard
//!   (`<sync_dir>/devices/<device_id>.jsonl`).
//! - Each device writes ONLY its own atomic open-tab snapshot
//!   (`<sync_dir>/devices/<device_id>.tabs.json`) and per-device cursor file
//!   (`<sync_dir>/cursors/<device_id>.json`).
//! - Optional plain-text Reading List `.md` files and deterministic conflict
//!   copies are mirrored under `<sync_dir>/reading-list/`.
//! - Single-file atomic snapshot/delta bundles (`export_bundle` / `import_bundle`)
//!   support both human-inspectable plaintext and passphrase-encrypted AEAD modes.

use crate::boundary::TrustBoundaryFirewall;
use crate::e2ee::{
    CipherSuite, DEFAULT_KDF_ITERATIONS, PassphraseCiphertext, open_with_passphrase,
    push_len_prefixed, seal_with_passphrase,
};
use crate::error::SyncError;
use crate::merge::SyncState;
use crate::oplog::{DeviceId, DeviceTabSnapshot, SYNC_SCHEMA_VERSION, SyncOp, sha256_hex};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Per-device cursor file stored at `<sync_dir>/cursors/<device_id>.json`.
///
/// Storing cursors per-device prevents multi-writer merge conflicts on a shared
/// manifest when syncing via Git or Syncthing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCursorRecord {
    pub schema_version: u32,
    pub device_id: DeviceId,
    pub updated_at_ms: u64,
    pub known_watermarks: BTreeMap<DeviceId, u64>,
}

/// Summary returned by a folder transport push/pull cycle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSyncReport {
    pub ops_appended: usize,
    pub ops_read: usize,
    pub shards_scanned: usize,
    pub reading_list_files_written: usize,
}

/// Mode 1 folder/Git transport operating on a shared directory (`~/Sync/omasium`).
#[derive(Clone, Debug)]
pub struct FolderTransport {
    root_dir: PathBuf,
    local_device_id: DeviceId,
}

impl FolderTransport {
    /// Open or initialize a [`FolderTransport`] rooted at `root_dir` for
    /// `local_device_id`.
    pub fn open(root_dir: impl AsRef<Path>, local_device_id: DeviceId) -> Result<Self, SyncError> {
        let root_dir = root_dir.as_ref().to_path_buf();
        fs::create_dir_all(root_dir.join("devices"))?;
        fs::create_dir_all(root_dir.join("cursors"))?;
        fs::create_dir_all(root_dir.join("reading-list"))?;
        Ok(Self {
            root_dir,
            local_device_id,
        })
    }

    #[must_use]
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    #[must_use]
    pub fn local_device_id(&self) -> &DeviceId {
        &self.local_device_id
    }

    /// Path to `device_id`'s append-only JSONL op-log shard:
    /// `<sync_dir>/devices/<device_id>.jsonl`.
    #[must_use]
    pub fn shard_path(&self, device_id: &DeviceId) -> PathBuf {
        self.root_dir
            .join("devices")
            .join(format!("{device_id}.jsonl"))
    }

    /// Path to `device_id`'s atomic open-tab snapshot file:
    /// `<sync_dir>/devices/<device_id>.tabs.json`.
    #[must_use]
    pub fn tabs_snapshot_path(&self, device_id: &DeviceId) -> PathBuf {
        self.root_dir
            .join("devices")
            .join(format!("{device_id}.tabs.json"))
    }

    /// Path to `device_id`'s per-device cursor file:
    /// `<sync_dir>/cursors/<device_id>.json`.
    #[must_use]
    pub fn cursor_path(&self, device_id: &DeviceId) -> PathBuf {
        self.root_dir
            .join("cursors")
            .join(format!("{device_id}.json"))
    }

    /// Append local device operations to **this device's own** shard
    /// `<sync_dir>/devices/<local_device_id>.jsonl`.
    ///
    /// Enforces zero-conflict ownership:
    /// - Refuses any op whose `op.device_id != self.local_device_id` with
    ///   [`SyncError::ForeignShardWrite`].
    /// - Validates every op through [`TrustBoundaryFirewall`] before writing.
    /// - Deduplicates by sequence number so re-calling with overlapping slices
    ///   never writes duplicate lines.
    pub fn append_local_ops(&self, ops: &[SyncOp]) -> Result<usize, SyncError> {
        let shard = self.shard_path(&self.local_device_id);
        let existing_max_seq = self.read_shard_max_seq(&shard)?;

        let mut to_append = Vec::new();
        for op in ops {
            if op.device_id != self.local_device_id {
                return Err(SyncError::ForeignShardWrite {
                    local: self.local_device_id.to_string(),
                    target: op.device_id.to_string(),
                });
            }
            op.validate()?;
            if op.seq > existing_max_seq {
                to_append.push(op);
            }
        }
        to_append.sort_by_key(|op| op.seq);

        if to_append.is_empty() {
            return Ok(0);
        }

        let mut file = OpenOptions::new().create(true).append(true).open(&shard)?;
        let mut last_written = existing_max_seq;
        let mut appended = 0usize;
        for op in to_append {
            if op.seq <= last_written {
                continue;
            }
            let line = serde_json::to_string(op)?;
            writeln!(file, "{line}")?;
            last_written = op.seq;
            appended += 1;
        }
        file.sync_all()?;
        Ok(appended)
    }

    /// Explicitly attempt to append ops to `target_device`'s shard — refuses
    /// any write where `target_device != self.local_device_id`.
    pub fn append_ops_to_shard(
        &self,
        target_device: &DeviceId,
        ops: &[SyncOp],
    ) -> Result<usize, SyncError> {
        if target_device != &self.local_device_id {
            return Err(SyncError::ForeignShardWrite {
                local: self.local_device_id.to_string(),
                target: target_device.to_string(),
            });
        }
        self.append_local_ops(ops)
    }

    /// Read and validate all operations across every device shard in
    /// `<sync_dir>/devices/*.jsonl` (plus optional `<sync_dir>/ops/*.jsonl`
    /// shards for compatibility with `docs/sync.md` §4).
    pub fn read_all_shard_ops(&self) -> Result<(Vec<SyncOp>, usize), SyncError> {
        self.read_shard_ops_filtered(false)
    }

    /// Read and validate operations strictly from **remote** peer shards in
    /// `<sync_dir>/devices/*.jsonl` (and optional `ops/*.jsonl`), skipping this
    /// device's own shard so local ops are never re-applied as remote operations.
    ///
    /// Returns `(remote_ops, total_shards_scanned)`.
    pub fn read_remote_shard_ops(&self) -> Result<(Vec<SyncOp>, usize), SyncError> {
        self.read_shard_ops_filtered(true)
    }

    /// Return the highest persisted sequence number in this device's own shard(s).
    pub fn local_shard_max_seq(&self) -> Result<u64, SyncError> {
        let mut max_seq = 0u64;
        for dir_name in ["devices", "ops"] {
            let shard = self
                .root_dir
                .join(dir_name)
                .join(format!("{}.jsonl", self.local_device_id));
            max_seq = max_seq.max(Self::read_shard_max_seq_at(&shard)?);
        }
        Ok(max_seq)
    }

    /// Read and validate only this device's own persisted local shard ops,
    /// deduplicated and sorted by ascending sequence number.
    pub fn read_local_shard_ops(&self) -> Result<Vec<SyncOp>, SyncError> {
        let (ops, _) = Self::read_device_shard_ops_readonly(&self.root_dir, &self.local_device_id)?;
        Ok(ops)
    }

    /// Read and validate `device_id`'s own persisted shard(s) under `root_dir`
    /// without creating any directories on disk.
    ///
    /// Returns `(ops_sorted_by_seq, max_seq)`.
    pub fn read_device_shard_ops_readonly(
        root_dir: &Path,
        device_id: &DeviceId,
    ) -> Result<(Vec<SyncOp>, u64), SyncError> {
        let mut by_seq = BTreeMap::new();
        let mut max_seq = 0u64;
        for dir_name in ["devices", "ops"] {
            let shard = root_dir.join(dir_name).join(format!("{device_id}.jsonl"));
            if !shard.is_file() {
                continue;
            }
            for op in Self::read_single_shard(&shard, device_id.as_str())? {
                if op.device_id != *device_id {
                    return Err(SyncError::ForeignShardWrite {
                        local: device_id.to_string(),
                        target: op.device_id.to_string(),
                    });
                }
                max_seq = max_seq.max(op.seq);
                by_seq.entry(op.seq).or_insert(op);
            }
        }
        Ok((by_seq.into_values().collect(), max_seq))
    }

    fn read_shard_ops_filtered(
        &self,
        skip_local_device: bool,
    ) -> Result<(Vec<SyncOp>, usize), SyncError> {
        let mut shard_files = Vec::new();
        for dir_name in ["devices", "ops"] {
            let dir = self.root_dir.join(dir_name);
            if !dir.exists() {
                continue;
            }
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("jsonl") && path.is_file() {
                    shard_files.push(path);
                }
            }
        }
        shard_files.sort();

        let mut ops = Vec::new();
        for path in &shard_files {
            let shard_stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_owned();
            if skip_local_device && shard_stem == self.local_device_id.as_str() {
                continue;
            }
            for op in Self::read_single_shard(path, &shard_stem)? {
                if skip_local_device && op.device_id == self.local_device_id {
                    continue;
                }
                ops.push(op);
            }
        }
        Ok((ops, shard_files.len()))
    }

    fn read_single_shard(path: &Path, expected_stem: &str) -> Result<Vec<SyncOp>, SyncError> {
        let file = fs::File::open(path)?;
        let reader = BufReader::new(file);
        let mut ops = Vec::new();
        for (line_idx, line_res) in reader.lines().enumerate() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let op: SyncOp = serde_json::from_str(trimmed).map_err(|err| {
                SyncError::InvalidOp(format!(
                    "malformed JSONL in {} line {}: {err}",
                    path.display(),
                    line_idx + 1
                ))
            })?;
            if !expected_stem.is_empty() && op.device_id.as_str() != expected_stem {
                return Err(SyncError::ForeignShardWrite {
                    local: expected_stem.to_owned(),
                    target: op.device_id.to_string(),
                });
            }
            op.validate()?;
            ops.push(op);
        }
        Ok(ops)
    }

    /// Atomically publish this device's own open-tab snapshot to
    /// `<sync_dir>/devices/<local_device_id>.tabs.json`.
    pub fn write_local_tabs_snapshot(
        &self,
        snapshot: &DeviceTabSnapshot,
    ) -> Result<PathBuf, SyncError> {
        if snapshot.device_id != self.local_device_id {
            return Err(SyncError::ForeignShardWrite {
                local: self.local_device_id.to_string(),
                target: snapshot.device_id.to_string(),
            });
        }
        TrustBoundaryFirewall::validate_open_tab_snapshot(snapshot)?;
        let target = self.tabs_snapshot_path(&self.local_device_id);
        let bytes = serde_json::to_vec_pretty(snapshot)?;
        atomic_write_file(&target, &bytes)?;
        Ok(target)
    }

    /// Read all devices' open-tab snapshot files from `<sync_dir>/devices/*.tabs.json`.
    pub fn read_all_tabs_snapshots(&self) -> Result<Vec<DeviceTabSnapshot>, SyncError> {
        let dir = self.root_dir.join("devices");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".tabs.json"))
                && path.is_file()
            {
                paths.push(path);
            }
        }
        paths.sort();

        let mut snapshots = Vec::new();
        for path in paths {
            let bytes = fs::read(&path)?;
            let snap: DeviceTabSnapshot = serde_json::from_slice(&bytes)?;
            TrustBoundaryFirewall::validate_open_tab_snapshot(&snap)?;
            snapshots.push(snap);
        }
        Ok(snapshots)
    }

    /// Atomically write this device's cursor file `<sync_dir>/cursors/<local_device_id>.json`.
    pub fn write_local_cursor(
        &self,
        watermarks: &BTreeMap<DeviceId, u64>,
        updated_at_ms: u64,
    ) -> Result<PathBuf, SyncError> {
        let record = DeviceCursorRecord {
            schema_version: SYNC_SCHEMA_VERSION,
            device_id: self.local_device_id.clone(),
            updated_at_ms,
            known_watermarks: watermarks.clone(),
        };
        let target = self.cursor_path(&self.local_device_id);
        let bytes = serde_json::to_vec_pretty(&record)?;
        atomic_write_file(&target, &bytes)?;
        Ok(target)
    }

    /// Read all peer cursor records from `<sync_dir>/cursors/*.json`.
    pub fn read_all_peer_cursors(
        &self,
    ) -> Result<BTreeMap<DeviceId, BTreeMap<DeviceId, u64>>, SyncError> {
        let dir = self.root_dir.join("cursors");
        if !dir.exists() {
            return Ok(BTreeMap::new());
        }
        let mut out = BTreeMap::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") || !path.is_file() {
                continue;
            }
            let bytes = fs::read(&path)?;
            let rec: DeviceCursorRecord = serde_json::from_slice(&bytes)?;
            out.insert(rec.device_id, rec.known_watermarks);
        }
        Ok(out)
    }

    /// Mirror converged live Reading List `.md` files and deterministic
    /// conflict copies into `<sync_dir>/reading-list/` using atomic writes.
    pub fn mirror_reading_list(&self, state: &SyncState) -> Result<usize, SyncError> {
        let rl_dir = self.root_dir.join("reading-list");
        fs::create_dir_all(&rl_dir)?;
        let items = state.live_reading_items()?;
        let mut written = 0usize;
        for item in items {
            if let Some(body) = item.body_markdown {
                let rel =
                    sanitize_mirror_filename(&item.record.file_path, &item.record.id.to_string())?;
                atomic_write_file(&rl_dir.join(rel), body.as_bytes())?;
                written += 1;
            }
            for conflict in item.conflict_copies {
                let rel = sanitize_mirror_filename(&conflict.conflict_filename, &conflict.sha256)?;
                atomic_write_file(&rl_dir.join(rel), conflict.body_markdown.as_bytes())?;
                written += 1;
            }
        }
        Ok(written)
    }

    /// List all device IDs that currently have a `.jsonl` shard in `<sync_dir>/devices/`.
    pub fn list_shard_devices(&self) -> Result<Vec<DeviceId>, SyncError> {
        let dir = self.root_dir.join("devices");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut devices = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                devices.push(DeviceId::new(stem)?);
            }
        }
        devices.sort();
        Ok(devices)
    }

    fn read_shard_max_seq(&self, shard_path: &Path) -> Result<u64, SyncError> {
        Self::read_shard_max_seq_at(shard_path)
    }

    fn read_shard_max_seq_at(shard_path: &Path) -> Result<u64, SyncError> {
        if !shard_path.exists() {
            return Ok(0);
        }
        let file = fs::File::open(shard_path)?;
        let reader = BufReader::new(file);
        let mut max_seq = 0u64;
        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let op: SyncOp = serde_json::from_str(trimmed)?;
            if op.seq > max_seq {
                max_seq = op.seq;
            }
        }
        Ok(max_seq)
    }
}

// ---------------------------------------------------------------------------
// Single-File Atomic Export / Import Snapshot Bundles (`docs/sync.md` §4 Mode 1)
// ---------------------------------------------------------------------------

/// Self-contained snapshot/delta sync bundle for air-gapped or manual transfer
/// (`omasium sync export` / `omasium sync import`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncBundle {
    pub schema_version: u32,
    pub bundle_id: String,
    pub exported_by: DeviceId,
    pub exported_at_ms: u64,
    pub ops: Vec<SyncOp>,
    pub open_tabs: Vec<DeviceTabSnapshot>,
    /// Optional content-addressed blobs (keyed by lowercase hex SHA-256).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub content_blobs: BTreeMap<String, Vec<u8>>,
    /// SHA-256 checksum over canonical `(ops, open_tabs, content_blobs)`.
    pub payload_sha256: String,
}

impl SyncBundle {
    /// Construct and checksum a validated [`SyncBundle`].
    pub fn build(
        bundle_id: impl Into<String>,
        exported_by: DeviceId,
        exported_at_ms: u64,
        ops: Vec<SyncOp>,
        open_tabs: Vec<DeviceTabSnapshot>,
        content_blobs: BTreeMap<String, Vec<u8>>,
    ) -> Result<Self, SyncError> {
        for op in &ops {
            op.validate()?;
        }
        for snap in &open_tabs {
            TrustBoundaryFirewall::validate_open_tab_snapshot(snap)?;
        }
        for (expected_sha, bytes) in &content_blobs {
            let actual = sha256_hex(bytes);
            if actual != *expected_sha {
                return Err(SyncError::InvalidOp(format!(
                    "content blob checksum mismatch: key '{expected_sha}' != sha256 '{actual}'"
                )));
            }
        }
        let payload_sha256 = compute_bundle_checksum(&ops, &open_tabs, &content_blobs)?;
        Ok(Self {
            schema_version: SYNC_SCHEMA_VERSION,
            bundle_id: bundle_id.into(),
            exported_by,
            exported_at_ms,
            ops,
            open_tabs,
            content_blobs,
            payload_sha256,
        })
    }

    /// Verify schema version, SHA-256 payload checksum, blob digests, and
    /// Tier-C / Tier-B firewall invariants for every op and tab snapshot.
    pub fn verify(&self) -> Result<(), SyncError> {
        if self.schema_version != SYNC_SCHEMA_VERSION {
            return Err(SyncError::InvalidOp(format!(
                "unsupported bundle schema_version {}",
                self.schema_version
            )));
        }
        let actual_sha = compute_bundle_checksum(&self.ops, &self.open_tabs, &self.content_blobs)?;
        if actual_sha != self.payload_sha256 {
            return Err(SyncError::CryptoError(format!(
                "bundle checksum mismatch: expected '{}', got '{actual_sha}'",
                self.payload_sha256
            )));
        }
        for (expected_sha, bytes) in &self.content_blobs {
            let actual = sha256_hex(bytes);
            if actual != *expected_sha {
                return Err(SyncError::CryptoError(format!(
                    "bundle content blob digest mismatch for '{expected_sha}'"
                )));
            }
        }
        for op in &self.ops {
            op.validate()?;
        }
        for snap in &self.open_tabs {
            TrustBoundaryFirewall::validate_open_tab_snapshot(snap)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "format", rename_all = "snake_case")]
enum BundleFileEnvelope {
    Plaintext {
        bundle: SyncBundle,
    },
    Encrypted {
        schema_version: u32,
        exported_by: DeviceId,
        exported_at_ms: u64,
        ciphertext: PassphraseCiphertext,
    },
}

/// Atomically export a [`SyncBundle`] to `path` (plaintext or passphrase-encrypted).
pub fn export_bundle(
    path: impl AsRef<Path>,
    bundle: &SyncBundle,
    passphrase: Option<&str>,
) -> Result<(), SyncError> {
    export_bundle_with_kdf(path, bundle, passphrase, DEFAULT_KDF_ITERATIONS)
}

/// Atomically export a [`SyncBundle`] to `path` with explicit KDF iteration count.
pub fn export_bundle_with_kdf(
    path: impl AsRef<Path>,
    bundle: &SyncBundle,
    passphrase: Option<&str>,
    kdf_iterations: u32,
) -> Result<(), SyncError> {
    bundle.verify()?;
    let envelope = match passphrase {
        None => BundleFileEnvelope::Plaintext {
            bundle: bundle.clone(),
        },
        Some(pass) => {
            let aad = bundle_aad(&bundle.exported_by, bundle.exported_at_ms);
            let plaintext = serde_json::to_vec(bundle)?;
            let ciphertext = seal_with_passphrase(
                pass,
                &aad,
                &plaintext,
                CipherSuite::ChaCha20Poly1305,
                kdf_iterations,
            )?;
            BundleFileEnvelope::Encrypted {
                schema_version: SYNC_SCHEMA_VERSION,
                exported_by: bundle.exported_by.clone(),
                exported_at_ms: bundle.exported_at_ms,
                ciphertext,
            }
        }
    };
    let wire = serde_json::to_vec_pretty(&envelope)?;
    atomic_write_file(path.as_ref(), &wire)
}

/// Import and verify a [`SyncBundle`] from `path` (decrypting if encrypted).
pub fn import_bundle(
    path: impl AsRef<Path>,
    passphrase: Option<&str>,
) -> Result<SyncBundle, SyncError> {
    let wire = fs::read(path.as_ref())?;
    let envelope: BundleFileEnvelope = serde_json::from_slice(&wire)?;
    let bundle = match envelope {
        BundleFileEnvelope::Plaintext { bundle } => bundle,
        BundleFileEnvelope::Encrypted {
            schema_version,
            exported_by,
            exported_at_ms,
            ciphertext,
        } => {
            if schema_version != SYNC_SCHEMA_VERSION {
                return Err(SyncError::InvalidOp(format!(
                    "unsupported encrypted bundle schema_version {schema_version}"
                )));
            }
            let pass = passphrase.ok_or_else(|| {
                SyncError::CryptoError("encrypted sync bundle requires a passphrase".to_owned())
            })?;
            let aad = bundle_aad(&exported_by, exported_at_ms);
            let plain = open_with_passphrase(&ciphertext, pass, &aad)?;
            serde_json::from_slice(&plain)?
        }
    };
    bundle.verify()?;
    Ok(bundle)
}

fn bundle_aad(exported_by: &DeviceId, exported_at_ms: u64) -> Vec<u8> {
    let mut aad = Vec::with_capacity(48 + exported_by.as_str().len());
    aad.extend_from_slice(b"omasium-sync-bundle-v1");
    push_len_prefixed(&mut aad, exported_by.as_str().as_bytes());
    aad.extend_from_slice(&exported_at_ms.to_be_bytes());
    aad
}

fn compute_bundle_checksum(
    ops: &[SyncOp],
    open_tabs: &[DeviceTabSnapshot],
    content_blobs: &BTreeMap<String, Vec<u8>>,
) -> Result<String, SyncError> {
    #[derive(Serialize)]
    struct ChecksumPayload<'a> {
        ops: &'a [SyncOp],
        open_tabs: &'a [DeviceTabSnapshot],
        content_blobs: &'a BTreeMap<String, Vec<u8>>,
    }
    let bytes = serde_json::to_vec(&ChecksumPayload {
        ops,
        open_tabs,
        content_blobs,
    })?;
    Ok(sha256_hex(&bytes))
}

fn sanitize_mirror_filename(raw: &str, fallback: &str) -> Result<String, SyncError> {
    TrustBoundaryFirewall::validate_relative_sync_path(raw, "reading_list.mirror_path")?;
    let name = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    if name.ends_with(".md") {
        Ok(name.to_owned())
    } else {
        Ok(format!("{name}.md"))
    }
}

/// Write `bytes` atomically to `target` via sibling temp file + `sync_all` + `rename`.
pub(crate) fn atomic_write_file(target: &Path, bytes: &[u8]) -> Result<(), SyncError> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let pid = std::process::id();
    let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sync");
    let tmp_path = target.with_file_name(format!(".{file_name}.tmp.{pid}.{seq}"));

    let mut file = fs::File::create(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, target)?;
    Ok(())
}
