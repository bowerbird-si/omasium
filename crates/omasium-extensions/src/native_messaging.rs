//! Linux `NativeMessagingHosts` discovery, validation, symlink projection into
//! `<root_cache_path>/NativeMessagingHosts/`, stale symlink cleanup, and diagnostics audit
//! (`BWB-1673`, `docs/auth-extensions.md` §2.3, `docs/phase-3-auth-extensions.md` §3.2 item 4).
//!
//! # Phase 3 Empirical CEF 158 Ground Truth
//! CEF 158 overrides Chromium's `DIR_USER_DATA` to `CefSettings.root_cache_path`. Consequently,
//! Chromium resolves user-level native messaging host manifests **strictly** from
//! `<root_cache_path>/NativeMessagingHosts/` — ignoring `~/.config/chromium/NativeMessagingHosts/`
//! and `<profile_cache_path>/NativeMessagingHosts/`.
//!
//! This module discovers Chromium-format host manifests across ordered Linux source directories
//! (precedence: Omasium user > Chromium user > system), validates schema + target executable,
//! projects winning manifests as symlinks into `<root_cache_path>/NativeMessagingHosts/`, cleans
//! up stale or dangling symlinks, and emits a structured [`NativeMessagingAudit`] for
//! `omasium setup vault` and the `About` tab.

use crate::crx3::{create_dir_all_private, is_valid_extension_id, open_private_file_create_new};
use crate::error::ExtensionsError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Subdirectory under CEF `root_cache_path` where CEF 158 resolves user native-messaging hosts.
pub const NATIVE_MESSAGING_HOSTS_SUBDIR: &str = "NativeMessagingHosts";

/// Hidden state file inside `<root_cache_path>/NativeMessagingHosts/` tracking Omasium-projected symlinks.
const PROJECTION_STATE_FILENAME: &str = ".omasium-projected.json";

/// Well-known Linux desktop password-manager native messaging host names.
const KNOWN_NATIVE_HOST_MANAGERS: &[(&str, &str)] = &[
    ("com.1password.1password", "1Password Desktop"),
    ("com.8bit.bitwarden", "Bitwarden Desktop"),
    ("org.keepassxc.keepassxc_browser", "KeePassXC"),
];

static SYMLINK_NONCE: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Source Directories & Precedence
// ---------------------------------------------------------------------------

/// Precedence tier of a native messaging host source directory.
///
/// Ordered from highest to lowest precedence:
/// `OmasiumUser` > `ChromiumUser` > `System`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeHostSourceTier {
    OmasiumUser,
    ChromiumUser,
    System,
}

/// One ordered source directory scanned for Chromium native messaging host `.json` manifests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeHostSourceDir {
    pub label: String,
    pub tier: NativeHostSourceTier,
    pub path: PathBuf,
}

impl NativeHostSourceDir {
    #[must_use]
    pub fn new(
        label: impl Into<String>,
        tier: NativeHostSourceTier,
        path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            label: label.into(),
            tier,
            path: path.into(),
        }
    }
}

/// Ordered list of native messaging host source directories (highest precedence first).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeMessagingSources {
    pub dirs: Vec<NativeHostSourceDir>,
}

impl NativeMessagingSources {
    /// Construct the standard Linux/Omarchy source directory list in strict precedence order:
    /// 1. Omasium user dirs (`~/.config/omasium/native-messaging-hosts`,
    ///    `~/.config/omasium/NativeMessagingHosts`)
    /// 2. Chromium user dir (`~/.config/chromium/NativeMessagingHosts`, when
    ///    `read_chromium_native_hosts` is `true`)
    /// 3. System dirs (`/etc/omasium/native-messaging-hosts`,
    ///    `/etc/chromium/native-messaging-hosts`, `/etc/opt/chrome/native-messaging-hosts`)
    #[must_use]
    pub fn system_default(read_chromium_native_hosts: bool) -> Self {
        let config_root = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from(".config"));

        Self::from_roots(&config_root, Path::new("/etc"), read_chromium_native_hosts)
    }

    /// Construct standard source layout rooted at injectable `config_root` and `etc_root`
    /// (deterministic for tests without reading host environment variables).
    #[must_use]
    pub fn from_roots(
        config_root: &Path,
        etc_root: &Path,
        read_chromium_native_hosts: bool,
    ) -> Self {
        let mut dirs = vec![
            NativeHostSourceDir::new(
                "omasium-user",
                NativeHostSourceTier::OmasiumUser,
                config_root.join("omasium").join("native-messaging-hosts"),
            ),
            NativeHostSourceDir::new(
                "omasium-user-compat",
                NativeHostSourceTier::OmasiumUser,
                config_root.join("omasium").join("NativeMessagingHosts"),
            ),
        ];

        if read_chromium_native_hosts {
            dirs.push(NativeHostSourceDir::new(
                "chromium-user",
                NativeHostSourceTier::ChromiumUser,
                config_root.join("chromium").join("NativeMessagingHosts"),
            ));
        }

        dirs.push(NativeHostSourceDir::new(
            "omasium-system",
            NativeHostSourceTier::System,
            etc_root.join("omasium").join("native-messaging-hosts"),
        ));
        dirs.push(NativeHostSourceDir::new(
            "chromium-system",
            NativeHostSourceTier::System,
            etc_root.join("chromium").join("native-messaging-hosts"),
        ));
        dirs.push(NativeHostSourceDir::new(
            "chrome-system",
            NativeHostSourceTier::System,
            etc_root
                .join("opt")
                .join("chrome")
                .join("native-messaging-hosts"),
        ));

        Self { dirs }
    }

    /// Construct from an explicit ordered list of source directories (highest precedence first).
    #[must_use]
    pub const fn custom(dirs: Vec<NativeHostSourceDir>) -> Self {
        Self { dirs }
    }
}

/// Resolve the exact CEF 158 native-messaging target directory `<root_cache_path>/NativeMessagingHosts`.
#[must_use]
pub fn target_dir_for_root_cache(root_cache_path: &Path) -> PathBuf {
    root_cache_path.join(NATIVE_MESSAGING_HOSTS_SUBDIR)
}

// ---------------------------------------------------------------------------
// Chromium Native Messaging Host Manifest Parser & Validator
// ---------------------------------------------------------------------------

/// Parsed and schema-validated Chromium native messaging host JSON manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeMessagingHostManifest {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    #[serde(rename = "type")]
    pub host_type: String,
    pub allowed_origins: Vec<String>,
}

/// Validate a Chromium native messaging host name (`^[a-z0-9_]+(\.[a-z0-9_]+)*$`).
#[must_use]
pub fn is_valid_native_host_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') {
        return false;
    }
    name.split('.').all(|seg| {
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// Validate a Chromium native messaging `allowed_origins` entry (`chrome-extension://<32-char-id>/`).
#[must_use]
pub fn is_valid_allowed_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("chrome-extension://") else {
        return false;
    };
    let Some(ext_id) = rest.strip_suffix('/') else {
        return false;
    };
    is_valid_extension_id(ext_id)
}

/// Parse and validate a Chromium native messaging host manifest JSON string.
pub fn parse_native_host_manifest_str(raw: &str) -> Result<NativeMessagingHostManifest, String> {
    let cleaned = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let manifest: NativeMessagingHostManifest =
        serde_json::from_str(cleaned).map_err(|err| format!("invalid JSON: {err}"))?;

    if !is_valid_native_host_name(&manifest.name) {
        return Err(format!(
            "invalid host `name` `{}` (expected dot-separated lowercase alphanumeric/underscore segments)",
            manifest.name
        ));
    }
    if manifest.description.trim().is_empty() {
        return Err("`description` must not be empty".to_owned());
    }
    if manifest.host_type != "stdio" {
        return Err(format!(
            "unsupported `type` `{}` (expected `stdio`)",
            manifest.host_type
        ));
    }
    if manifest.path.as_os_str().is_empty() {
        return Err("`path` must not be empty".to_owned());
    }
    if manifest.allowed_origins.is_empty() {
        return Err("`allowed_origins` must contain at least one extension origin".to_owned());
    }
    for origin in &manifest.allowed_origins {
        if !is_valid_allowed_origin(origin) {
            return Err(format!(
                "invalid `allowed_origins` entry `{origin}` (expected `chrome-extension://<32-char-id>/`)"
            ));
        }
    }

    Ok(manifest)
}

/// Look up a friendly password-manager label for a known native-messaging host identifier.
#[must_use]
pub fn known_native_host_manager(host_name: &str) -> Option<&'static str> {
    KNOWN_NATIVE_HOST_MANAGERS
        .iter()
        .find(|(id, _)| *id == host_name)
        .map(|(_, label)| *label)
}

/// Failure reason when validating a native messaging host's executable binary `path`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokenBinaryReason {
    RelativePath,
    Missing,
    NotAFile,
    NotExecutable,
}

/// Validate that a native messaging host binary `path` is absolute, exists, is a regular file,
/// and has executable permissions.
pub fn validate_host_binary(binary_path: &Path) -> Result<(), BrokenBinaryReason> {
    if !binary_path.is_absolute() {
        return Err(BrokenBinaryReason::RelativePath);
    }
    let Ok(meta) = fs::metadata(binary_path) else {
        return Err(BrokenBinaryReason::Missing);
    };
    if !meta.is_file() {
        return Err(BrokenBinaryReason::NotAFile);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(BrokenBinaryReason::NotExecutable);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Audit Report Model & Symlink Projection Engine
// ---------------------------------------------------------------------------

/// Action performed on a projected symlink inside `<root_cache_path>/NativeMessagingHosts/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionAction {
    Created,
    Updated,
    Unchanged,
}

/// Audit summary for a single source directory inspected during projection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceDirAudit {
    pub label: String,
    pub tier: NativeHostSourceTier,
    pub path: PathBuf,
    pub exists: bool,
    pub json_files_scanned: usize,
}

/// Record of a valid, executable native messaging host projected into `<root_cache_path>/NativeMessagingHosts/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectedHostRecord {
    pub host_name: String,
    pub description: String,
    pub source_tier: NativeHostSourceTier,
    pub source_label: String,
    pub source_path: PathBuf,
    pub symlink_path: PathBuf,
    pub binary_path: PathBuf,
    pub allowed_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_manager: Option<String>,
    pub action: ProjectionAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename_mismatch_note: Option<String>,
}

/// Record of a valid lower-precedence manifest shadowed by a higher-precedence manifest of the same host name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowedHostRecord {
    pub host_name: String,
    pub shadowed_tier: NativeHostSourceTier,
    pub shadowed_source_path: PathBuf,
    pub winning_tier: NativeHostSourceTier,
    pub winning_source_path: PathBuf,
}

/// Diagnostic record for a schema-valid manifest whose target binary is missing, non-executable, or invalid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokenBinaryRecord {
    pub host_name: String,
    pub source_tier: NativeHostSourceTier,
    pub manifest_path: PathBuf,
    pub binary_path: PathBuf,
    pub reason: BrokenBinaryReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_manager: Option<String>,
}

/// Diagnostic record for a `.json` file that failed Chromium native messaging schema validation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidManifestRecord {
    pub source_tier: NativeHostSourceTier,
    pub manifest_path: PathBuf,
    pub reason: String,
}

/// Structured audit report produced by [`project_native_messaging_hosts`] for
/// `omasium setup vault` and the `About` tab diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeMessagingAudit {
    pub target_dir: PathBuf,
    pub source_dirs: Vec<SourceDirAudit>,
    pub projected: Vec<ProjectedHostRecord>,
    pub shadowed: Vec<ShadowedHostRecord>,
    pub broken_binaries: Vec<BrokenBinaryRecord>,
    pub invalid_manifests: Vec<InvalidManifestRecord>,
    pub removed_stale_symlinks: Vec<PathBuf>,
    pub preserved_manual_files: Vec<PathBuf>,
}

impl NativeMessagingAudit {
    /// Returns true if no broken binaries, invalid manifests, or manual file conflicts were detected.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.broken_binaries.is_empty()
            && self.invalid_manifests.is_empty()
            && self.preserved_manual_files.is_empty()
    }

    /// Look up a projected host record by its native messaging host name.
    #[must_use]
    pub fn projected_host(&self, host_name: &str) -> Option<&ProjectedHostRecord> {
        self.projected.iter().find(|h| h.host_name == host_name)
    }

    /// Render a concise human-readable summary for `omasium setup vault` or `About` diagnostics.
    #[must_use]
    pub fn format_summary(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "NativeMessagingHosts projection -> {}",
            self.target_dir.display()
        );
        let _ = writeln!(
            out,
            "  projected: {}, shadowed: {}, broken binaries: {}, invalid manifests: {}, stale symlinks removed: {}",
            self.projected.len(),
            self.shadowed.len(),
            self.broken_binaries.len(),
            self.invalid_manifests.len(),
            self.removed_stale_symlinks.len()
        );
        for host in &self.projected {
            let mgr = host
                .known_manager
                .as_deref()
                .map_or_else(String::new, |m| format!(" ({m})"));
            let _ = writeln!(
                out,
                "  [ok] {}{mgr} <- {} ({:?})",
                host.host_name,
                host.source_path.display(),
                host.action
            );
        }
        for broken in &self.broken_binaries {
            let _ = writeln!(
                out,
                "  [broken-binary] {} -> {} ({:?})",
                broken.host_name,
                broken.binary_path.display(),
                broken.reason
            );
        }
        for invalid in &self.invalid_manifests {
            let _ = writeln!(
                out,
                "  [invalid] {}: {}",
                invalid.manifest_path.display(),
                invalid.reason
            );
        }
        out
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ProjectionState {
    projected_files: BTreeSet<String>,
}

struct DiscoveredWinner {
    manifest: NativeMessagingHostManifest,
    source_tier: NativeHostSourceTier,
    source_label: String,
    source_path: PathBuf,
    filename_mismatch_note: Option<String>,
}

/// Discover, validate, and symlink-project Linux `NativeMessagingHosts` manifests into
/// `<root_cache_path>/NativeMessagingHosts/`, cleaning up stale or dangling symlinks previously
/// projected by Omasium.
pub fn project_native_messaging_hosts(
    root_cache_path: &Path,
    sources: &NativeMessagingSources,
) -> Result<NativeMessagingAudit, ExtensionsError> {
    let target_dir = target_dir_for_root_cache(root_cache_path);
    create_dir_all_private(&target_dir)?;

    let prev_state = read_projection_state(&target_dir);
    let mut source_dirs_audit = Vec::with_capacity(sources.dirs.len());
    let mut winners: BTreeMap<String, DiscoveredWinner> = BTreeMap::new();
    let mut shadowed = Vec::new();
    let mut broken_binaries = Vec::new();
    let mut invalid_manifests = Vec::new();

    for source in &sources.dirs {
        let exists = source.path.is_dir();
        let mut json_files_scanned = 0usize;

        if exists {
            let mut entries: Vec<PathBuf> = fs::read_dir(&source.path)
                .map_err(|err| ExtensionsError::io(&source.path, err))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().and_then(|ext| ext.to_str()) == Some("json")
                        && fs::metadata(p).is_ok_and(|m| m.is_file())
                })
                .collect();
            entries.sort();

            for manifest_path in entries {
                json_files_scanned += 1;
                let raw = match fs::read_to_string(&manifest_path) {
                    Ok(text) => text,
                    Err(err) => {
                        invalid_manifests.push(InvalidManifestRecord {
                            source_tier: source.tier,
                            manifest_path,
                            reason: format!("failed to read manifest: {err}"),
                        });
                        continue;
                    }
                };

                let manifest = match parse_native_host_manifest_str(&raw) {
                    Ok(m) => m,
                    Err(reason) => {
                        invalid_manifests.push(InvalidManifestRecord {
                            source_tier: source.tier,
                            manifest_path,
                            reason,
                        });
                        continue;
                    }
                };

                if let Err(reason) = validate_host_binary(&manifest.path) {
                    broken_binaries.push(BrokenBinaryRecord {
                        known_manager: known_native_host_manager(&manifest.name).map(str::to_owned),
                        host_name: manifest.name,
                        source_tier: source.tier,
                        manifest_path,
                        binary_path: manifest.path,
                        reason,
                    });
                    continue;
                }

                if let Some(existing) = winners.get(&manifest.name) {
                    shadowed.push(ShadowedHostRecord {
                        host_name: manifest.name,
                        shadowed_tier: source.tier,
                        shadowed_source_path: manifest_path,
                        winning_tier: existing.source_tier,
                        winning_source_path: existing.source_path.clone(),
                    });
                    continue;
                }

                let expected_file = format!("{}.json", manifest.name);
                let actual_file = manifest_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                let filename_mismatch_note = if actual_file != expected_file {
                    Some(format!(
                        "source file `{actual_file}` projected as `{expected_file}` to match host name"
                    ))
                } else {
                    None
                };

                winners.insert(
                    manifest.name.clone(),
                    DiscoveredWinner {
                        manifest,
                        source_tier: source.tier,
                        source_label: source.label.clone(),
                        source_path: manifest_path,
                        filename_mismatch_note,
                    },
                );
            }
        }

        source_dirs_audit.push(SourceDirAudit {
            label: source.label.clone(),
            tier: source.tier,
            path: source.path.clone(),
            exists,
            json_files_scanned,
        });
    }

    let mut projected = Vec::new();
    let mut preserved_manual_files = Vec::new();
    let mut next_projected_files = BTreeSet::new();

    for (host_name, winner) in &winners {
        let link_filename = format!("{host_name}.json");
        let symlink_path = target_dir.join(&link_filename);

        match fs::symlink_metadata(&symlink_path) {
            Ok(meta) if !meta.file_type().is_symlink() => {
                // Respect manually placed regular files — never clobber them.
                preserved_manual_files.push(symlink_path);
                continue;
            }
            Ok(_) => {
                // Existing symlink: keep if already pointing to the winning source, else replace atomically.
                let current_target = fs::read_link(&symlink_path).ok();
                let action = if current_target.as_deref() == Some(winner.source_path.as_path()) {
                    ProjectionAction::Unchanged
                } else {
                    replace_symlink_atomically(&winner.source_path, &symlink_path)?;
                    ProjectionAction::Updated
                };
                next_projected_files.insert(link_filename);
                projected.push(ProjectedHostRecord {
                    host_name: host_name.clone(),
                    description: winner.manifest.description.clone(),
                    source_tier: winner.source_tier,
                    source_label: winner.source_label.clone(),
                    source_path: winner.source_path.clone(),
                    symlink_path,
                    binary_path: winner.manifest.path.clone(),
                    allowed_origins: winner.manifest.allowed_origins.clone(),
                    known_manager: known_native_host_manager(host_name).map(str::to_owned),
                    action,
                    filename_mismatch_note: winner.filename_mismatch_note.clone(),
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                create_symlink(&winner.source_path, &symlink_path)?;
                next_projected_files.insert(link_filename);
                projected.push(ProjectedHostRecord {
                    host_name: host_name.clone(),
                    description: winner.manifest.description.clone(),
                    source_tier: winner.source_tier,
                    source_label: winner.source_label.clone(),
                    source_path: winner.source_path.clone(),
                    symlink_path,
                    binary_path: winner.manifest.path.clone(),
                    allowed_origins: winner.manifest.allowed_origins.clone(),
                    known_manager: known_native_host_manager(host_name).map(str::to_owned),
                    action: ProjectionAction::Created,
                    filename_mismatch_note: winner.filename_mismatch_note.clone(),
                });
            }
            Err(err) => return Err(ExtensionsError::io(&symlink_path, err)),
        }
    }

    // Clean up stale & dangling symlinks inside `<root_cache_path>/NativeMessagingHosts/`.
    let removed_stale_symlinks = cleanup_stale_and_dangling_symlinks(
        &target_dir,
        &prev_state.projected_files,
        &next_projected_files,
        sources,
    )?;

    write_projection_state(
        &target_dir,
        &ProjectionState {
            projected_files: next_projected_files,
        },
    )?;

    Ok(NativeMessagingAudit {
        target_dir,
        source_dirs: source_dirs_audit,
        projected,
        shadowed,
        broken_binaries,
        invalid_manifests,
        removed_stale_symlinks,
        preserved_manual_files,
    })
}

fn cleanup_stale_and_dangling_symlinks(
    target_dir: &Path,
    previously_projected: &BTreeSet<String>,
    currently_projected: &BTreeSet<String>,
    sources: &NativeMessagingSources,
) -> Result<Vec<PathBuf>, ExtensionsError> {
    let mut removed = Vec::new();
    let mut removed_set = BTreeSet::new();

    // 1. Remove symlinks previously tracked by Omasium that are no longer active.
    for old_name in previously_projected {
        if currently_projected.contains(old_name) {
            continue;
        }
        let candidate = target_dir.join(old_name);
        if let Ok(meta) = fs::symlink_metadata(&candidate)
            && meta.file_type().is_symlink()
        {
            fs::remove_file(&candidate).map_err(|err| ExtensionsError::io(&candidate, err))?;
            removed_set.insert(candidate.clone());
            removed.push(candidate);
        }
    }

    // 2. Scan target_dir for any remaining dangling `.json` symlinks or stale symlinks pointing
    //    into configured source dirs. Never touch regular (non-symlink) files.
    let mut entries: Vec<PathBuf> = fs::read_dir(target_dir)
        .map_err(|err| ExtensionsError::io(target_dir, err))?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();

    for path in entries {
        if removed_set.contains(&path) {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if currently_projected.contains(file_name) || !file_name.ends_with(".json") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_symlink() {
            continue;
        }

        let is_dangling = !path.exists();
        let points_into_source_dir = fs::read_link(&path).is_ok_and(|link_target| {
            sources
                .dirs
                .iter()
                .any(|src| link_target.starts_with(&src.path))
        });

        if is_dangling || points_into_source_dir {
            fs::remove_file(&path).map_err(|err| ExtensionsError::io(&path, err))?;
            removed_set.insert(path.clone());
            removed.push(path);
        }
    }

    removed.sort();
    Ok(removed)
}

fn read_projection_state(target_dir: &Path) -> ProjectionState {
    let state_path = target_dir.join(PROJECTION_STATE_FILENAME);
    let Ok(raw) = fs::read_to_string(state_path) else {
        return ProjectionState::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn write_projection_state(
    target_dir: &Path,
    state: &ProjectionState,
) -> Result<(), ExtensionsError> {
    let state_path = target_dir.join(PROJECTION_STATE_FILENAME);
    let json = serde_json::to_string_pretty(state)
        .map_err(|err| ExtensionsError::json("serialize native messaging projection state", err))?;

    let nonce = SYMLINK_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = target_dir.join(format!(
        ".{PROJECTION_STATE_FILENAME}.tmp.{}-{nonce}",
        std::process::id()
    ));

    let write_res = (|| -> Result<(), ExtensionsError> {
        let mut file = open_private_file_create_new(&tmp_path)?;
        file.write_all(json.as_bytes())
            .map_err(|err| ExtensionsError::io(&tmp_path, err))?;
        file.write_all(b"\n")
            .map_err(|err| ExtensionsError::io(&tmp_path, err))?;
        file.sync_all()
            .map_err(|err| ExtensionsError::io(&tmp_path, err))?;
        fs::rename(&tmp_path, &state_path).map_err(|err| ExtensionsError::io(&state_path, err))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

fn create_symlink(original: &Path, link: &Path) -> Result<(), ExtensionsError> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link).map_err(|err| ExtensionsError::io(link, err))
    }
    #[cfg(not(unix))]
    {
        let _ = original;
        Err(ExtensionsError::io(
            link,
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "symlink projection is only supported on Unix platforms",
            ),
        ))
    }
}

fn replace_symlink_atomically(original: &Path, link: &Path) -> Result<(), ExtensionsError> {
    let parent = link.parent().unwrap_or_else(|| Path::new("."));
    let leaf = link.file_name().and_then(|n| n.to_str()).unwrap_or("host");
    let nonce = SYMLINK_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_link = parent.join(format!(".{leaf}.tmp.{}-{nonce}", std::process::id()));

    create_symlink(original, &tmp_link)?;
    if let Err(err) = fs::rename(&tmp_link, link) {
        let _ = fs::remove_file(&tmp_link);
        return Err(ExtensionsError::io(link, err));
    }
    Ok(())
}
