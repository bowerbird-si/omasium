//! Per-profile extension registry (`extensions.json`), zero-clutter max-2 top-bar pinning,
//! CEF 158 launch planning (`CefExtensionLaunchPlan`), and offline update-check manifest
//! metadata & version comparison (`BWB-1673`, `docs/auth-extensions.md`, `docs/phase-3-auth-extensions.md`).

use crate::crx3::{
    UnpackLimits, create_dir_all_private, open_private_file_create_new, parse_and_verify_crx3,
    unpack_zip_safe, validate_extension_id,
};
use crate::error::ExtensionsError;
use crate::manifest::{
    ExtensionCapabilities, ExtensionManifest, PasskeyCandidate, PasskeyConflict,
    analyze_capabilities, detect_passkey_conflicts, load_manifest_from_dir,
};
use omasium_config::ExtensionsConfig;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering as CmpOrdering;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

/// Hard zero-clutter top-bar invariant: at most 2 user-pinned extension slots per profile
/// (0 pinned by default; `docs/auth-extensions.md` §5).
pub const MAX_PINNED_EXTENSIONS: usize = 2;

/// Current serialized schema version of `<profile>/extensions/extensions.json`.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

/// Filename of the per-profile persisted extension catalog.
pub const CATALOG_FILENAME: &str = "extensions.json";

/// Standard Chrome Web Store Omaha CRX3 update endpoint (queried with zero cookies).
pub const CHROME_WEB_STORE_UPDATE_URL: &str = "https://clients2.google.com/service/update2/crx";

/// Default pinned Chromium engine version advertised in update-check requests (`docs/phase-3-auth-extensions.md`).
pub const DEFAULT_CHROMIUM_PROD_VERSION: &str = "158.0.8127.108";

static TMP_FILE_NONCE: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Persisted Catalog & Extension Records
// ---------------------------------------------------------------------------

/// Origin of an installed extension.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallSource {
    #[default]
    CrxFile,
    ChromeWebStore,
    UnpackedLocal,
}

/// Per-extension host access UX selector exposed in the `About` tab (`docs/auth-extensions.md` §5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteAccessMode {
    OnClick,
    ThisSite,
    #[default]
    AllSites,
}

/// Metadata stored per installed extension in `<profile>/extensions/extensions.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledExtension {
    pub id: String,
    pub version: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub manifest_version: u32,
    pub unpacked_dir: PathBuf,
    pub enabled: bool,
    #[serde(default)]
    pub site_access: SiteAccessMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_sites: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_popup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_url: Option<String>,
    #[serde(default)]
    pub install_source: InstallSource,
    pub capabilities: ExtensionCapabilities,
    pub installed_at_epoch_secs: u64,
    pub updated_at_epoch_secs: u64,
}

impl InstalledExtension {
    /// Construct an [`InstalledExtension`] from an already-unpacked directory and parsed manifest.
    #[must_use]
    pub fn from_manifest(
        id: String,
        unpacked_dir: PathBuf,
        manifest: &ExtensionManifest,
        install_source: InstallSource,
        now_epoch_secs: u64,
    ) -> Self {
        let capabilities = analyze_capabilities(&id, manifest, Some(&unpacked_dir));
        Self {
            id,
            version: manifest.version.clone(),
            name: manifest.name.clone(),
            description: manifest.description.clone(),
            manifest_version: manifest.manifest_version,
            unpacked_dir,
            enabled: true,
            site_access: SiteAccessMode::AllSites,
            allowed_sites: Vec::new(),
            default_popup: manifest.effective_popup().map(str::to_owned),
            default_icon: manifest.effective_icon(32).map(str::to_owned),
            update_url: manifest.update_url.clone(),
            install_source,
            capabilities,
            installed_at_epoch_secs: now_epoch_secs,
            updated_at_epoch_secs: now_epoch_secs,
        }
    }

    /// Build a Chrome extension popup URL (`chrome-extension://<id>/<default_popup>`) when defined.
    #[must_use]
    pub fn popup_url(&self) -> Option<String> {
        let popup = self.default_popup.as_deref()?.trim_start_matches('/');
        if popup.is_empty() {
            return None;
        }
        Some(format!("chrome-extension://{}/{popup}", self.id))
    }
}

/// Serialized JSON representation of a single profile's extension catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionCatalog {
    pub schema_version: u32,
    pub profile: String,
    #[serde(default)]
    pub extensions: BTreeMap<String, InstalledExtension>,
    /// Ordered top-bar pinned extension IDs (0 by default, hard cap [`MAX_PINNED_EXTENSIONS`]).
    #[serde(default)]
    pub pinned: Vec<String>,
}

impl ExtensionCatalog {
    /// Create a fresh empty catalog with 0 pinned slots.
    #[must_use]
    pub fn new(profile: impl Into<String>) -> Self {
        Self {
            schema_version: CATALOG_SCHEMA_VERSION,
            profile: profile.into(),
            extensions: BTreeMap::new(),
            pinned: Vec::new(),
        }
    }
}

/// Profile-scoped extension manager backed by `<extensions_dir>/extensions.json`.
#[derive(Clone, Debug)]
pub struct ProfileExtensionRegistry {
    extensions_dir: PathBuf,
    catalog: ExtensionCatalog,
}

impl ProfileExtensionRegistry {
    /// Open or initialize a profile's extension registry at `extensions_dir`.
    ///
    /// If `<extensions_dir>/extensions.json` does not exist yet, initializes an empty in-memory
    /// catalog (with 0 pinned extensions); directories and files are created with `0700`/`0600`
    /// owner-only permissions on first mutation or explicit [`save`](Self::save).
    pub fn open(
        profile: impl Into<String>,
        extensions_dir: impl Into<PathBuf>,
    ) -> Result<Self, ExtensionsError> {
        let profile = profile.into();
        validate_profile_name(&profile)?;
        let extensions_dir = extensions_dir.into();
        let catalog_path = extensions_dir.join(CATALOG_FILENAME);

        let catalog = if catalog_path.exists() {
            let raw = fs::read_to_string(&catalog_path)
                .map_err(|err| ExtensionsError::io(&catalog_path, err))?;
            let loaded: ExtensionCatalog = serde_json::from_str(&raw)
                .map_err(|err| ExtensionsError::json("extensions.json", err))?;
            validate_loaded_catalog(&loaded)?;
            loaded
        } else {
            ExtensionCatalog::new(profile)
        };

        Ok(Self {
            extensions_dir,
            catalog,
        })
    }

    /// Profile name owning this registry.
    #[must_use]
    pub fn profile(&self) -> &str {
        &self.catalog.profile
    }

    /// Root directory where unpacked extensions and `extensions.json` reside.
    #[must_use]
    pub fn extensions_dir(&self) -> &Path {
        &self.extensions_dir
    }

    /// Full path to `extensions.json`.
    #[must_use]
    pub fn catalog_path(&self) -> PathBuf {
        self.extensions_dir.join(CATALOG_FILENAME)
    }

    /// Read-only view of the underlying serialized [`ExtensionCatalog`].
    #[must_use]
    pub const fn catalog(&self) -> &ExtensionCatalog {
        &self.catalog
    }

    /// All installed extensions keyed by 32-char Chrome extension ID.
    #[must_use]
    pub const fn extensions(&self) -> &BTreeMap<String, InstalledExtension> {
        &self.catalog.extensions
    }

    /// Look up one installed extension by ID.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&InstalledExtension> {
        self.catalog.extensions.get(id)
    }

    /// Ordered top-bar pinned extension IDs (`len() <= MAX_PINNED_EXTENSIONS`).
    #[must_use]
    pub fn pinned_ids(&self) -> &[String] {
        &self.catalog.pinned
    }

    /// Resolve currently pinned extensions in top-bar slot order.
    #[must_use]
    pub fn pinned_extensions(&self) -> Vec<&InstalledExtension> {
        self.catalog
            .pinned
            .iter()
            .filter_map(|id| self.catalog.extensions.get(id))
            .collect()
    }

    /// Persist `extensions.json` atomically (`0700` dir, `0600` temp file -> fsync -> rename).
    pub fn save(&self) -> Result<(), ExtensionsError> {
        create_dir_all_private(&self.extensions_dir)?;
        let catalog_path = self.catalog_path();
        let json = serde_json::to_string_pretty(&self.catalog)
            .map_err(|err| ExtensionsError::json("serialize extensions.json", err))?;

        let nonce = TMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.extensions_dir.join(format!(
            ".{CATALOG_FILENAME}.tmp.{}-{nonce}",
            std::process::id()
        ));

        let write_result = (|| -> Result<(), ExtensionsError> {
            let mut file = open_private_file_create_new(&tmp_path)?;
            file.write_all(json.as_bytes())
                .map_err(|err| ExtensionsError::io(&tmp_path, err))?;
            file.write_all(b"\n")
                .map_err(|err| ExtensionsError::io(&tmp_path, err))?;
            file.sync_all()
                .map_err(|err| ExtensionsError::io(&tmp_path, err))?;
            fs::rename(&tmp_path, &catalog_path)
                .map_err(|err| ExtensionsError::io(&catalog_path, err))?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result
    }

    /// Verify, atomically unpack, parse manifest + locales, and install/upgrade a CRX3 package.
    ///
    /// Unpacks into `<extensions_dir>/<extension_id>/<version>/` per `docs/auth-extensions.md` §2.1.
    pub fn install_crx3_bytes(
        &mut self,
        crx_bytes: &[u8],
        expected_extension_id: Option<&str>,
        source: InstallSource,
        limits: &UnpackLimits,
    ) -> Result<&InstalledExtension, ExtensionsError> {
        let parsed =
            parse_and_verify_crx3(crx_bytes, expected_extension_id, limits.max_header_bytes)?;
        let ext_id = parsed.extension_id.clone();

        // Unpack into a temporary version-staging directory first so we can inspect the exact
        // manifest `version` before moving to `<extensions_dir>/<ext_id>/<version>/`.
        let ext_root = self.extensions_dir.join(&ext_id);
        create_dir_all_private(&ext_root)?;

        let nonce = TMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
        let unpack_stage = ext_root.join(format!(".unpack-{}-{nonce}", std::process::id()));
        let stage_limits = UnpackLimits {
            replace_existing: true,
            ..limits.clone()
        };
        if let Err(err) = unpack_zip_safe(parsed.zip_payload, &unpack_stage, &stage_limits) {
            let _ = fs::remove_dir_all(&unpack_stage);
            return Err(err);
        }

        let manifest = match load_manifest_from_dir(&unpack_stage) {
            Ok(m) => m,
            Err(err) => {
                let _ = fs::remove_dir_all(&unpack_stage);
                return Err(err);
            }
        };

        let safe_version = sanitize_version_dir_segment(&manifest.version)?;
        let version_dir = ext_root.join(&safe_version);
        if let Err(err) = swap_version_dir(&unpack_stage, &version_dir, limits.replace_existing) {
            let _ = fs::remove_dir_all(&unpack_stage);
            return Err(err);
        }

        let now = now_epoch_secs();
        let previous = self.catalog.extensions.get(&ext_id).cloned();
        let mut record =
            InstalledExtension::from_manifest(ext_id.clone(), version_dir, &manifest, source, now);
        if let Some(prev) = previous {
            record.enabled = prev.enabled;
            record.site_access = prev.site_access;
            record.allowed_sites = prev.allowed_sites;
            record.installed_at_epoch_secs = prev.installed_at_epoch_secs;
        }

        self.sync_disabled_marker(&ext_id, record.enabled)?;
        self.catalog.extensions.insert(ext_id.clone(), record);
        self.save()?;

        self.catalog
            .extensions
            .get(&ext_id)
            .ok_or(ExtensionsError::ExtensionNotFound { id: ext_id })
    }

    /// Read a CRX3 file from disk and install/upgrade it into this profile.
    pub fn install_crx3_file(
        &mut self,
        crx_path: &Path,
        expected_extension_id: Option<&str>,
        source: InstallSource,
        limits: &UnpackLimits,
    ) -> Result<&InstalledExtension, ExtensionsError> {
        let bytes = fs::read(crx_path).map_err(|err| ExtensionsError::io(crx_path, err))?;
        self.install_crx3_bytes(&bytes, expected_extension_id, source, limits)
    }

    /// Register an already-unpacked extension directory (e.g. local development or migrated tree).
    pub fn register_unpacked(
        &mut self,
        id: &str,
        unpacked_dir: PathBuf,
        source: InstallSource,
    ) -> Result<&InstalledExtension, ExtensionsError> {
        validate_extension_id(id)?;
        let manifest = load_manifest_from_dir(&unpacked_dir)?;
        let now = now_epoch_secs();
        let previous = self.catalog.extensions.get(id).cloned();
        let mut record =
            InstalledExtension::from_manifest(id.to_owned(), unpacked_dir, &manifest, source, now);
        if let Some(prev) = previous {
            record.enabled = prev.enabled;
            record.site_access = prev.site_access;
            record.allowed_sites = prev.allowed_sites;
            record.installed_at_epoch_secs = prev.installed_at_epoch_secs;
        }
        self.catalog.extensions.insert(id.to_owned(), record);
        self.save()?;
        self.catalog
            .extensions
            .get(id)
            .ok_or_else(|| ExtensionsError::ExtensionNotFound { id: id.to_owned() })
    }

    /// Enable or disable an installed extension and persist `extensions.json`.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), ExtensionsError> {
        let Some(ext) = self.catalog.extensions.get_mut(id) else {
            return Err(ExtensionsError::ExtensionNotFound { id: id.to_owned() });
        };
        ext.enabled = enabled;
        ext.updated_at_epoch_secs = now_epoch_secs();
        self.sync_disabled_marker(id, enabled)?;
        self.save()
    }

    /// Configure per-site access mode (`OnClick`, `ThisSite`, `AllSites`) for an extension.
    pub fn set_site_access(
        &mut self,
        id: &str,
        mode: SiteAccessMode,
        allowed_sites: Vec<String>,
    ) -> Result<(), ExtensionsError> {
        let Some(ext) = self.catalog.extensions.get_mut(id) else {
            return Err(ExtensionsError::ExtensionNotFound { id: id.to_owned() });
        };
        ext.site_access = mode;
        ext.allowed_sites = allowed_sites;
        ext.updated_at_epoch_secs = now_epoch_secs();
        self.save()
    }

    /// Pin an installed extension to the next available top-bar slot (max [`MAX_PINNED_EXTENSIONS`]).
    ///
    /// - If `id` is already pinned, returns its existing 1-based slot number without error.
    /// - If [`MAX_PINNED_EXTENSIONS`] (2) slots are already occupied, returns
    ///   [`ExtensionsError::PinnedLimitReached`] and NEVER silently evicts an existing slot.
    pub fn pin(&mut self, id: &str) -> Result<usize, ExtensionsError> {
        if !self.catalog.extensions.contains_key(id) {
            return Err(ExtensionsError::ExtensionNotFound { id: id.to_owned() });
        }
        if let Some(idx) = self.catalog.pinned.iter().position(|p| p == id) {
            return Ok(idx + 1);
        }
        if self.catalog.pinned.len() >= MAX_PINNED_EXTENSIONS {
            return Err(ExtensionsError::PinnedLimitReached {
                max: MAX_PINNED_EXTENSIONS,
                current: self.catalog.pinned.clone(),
            });
        }
        self.catalog.pinned.push(id.to_owned());
        let slot = self.catalog.pinned.len();
        self.save()?;
        Ok(slot)
    }

    /// Pin an installed extension at a specific 1-based top-bar slot (`1..=MAX_PINNED_EXTENSIONS`).
    ///
    /// Never silently evicts a different extension when both slots are full: returns
    /// [`ExtensionsError::PinnedLimitReached`]. Use [`replace_pinned_slot`](Self::replace_pinned_slot)
    /// when the user explicitly confirms replacing an occupied slot.
    pub fn pin_at_slot(&mut self, id: &str, slot: usize) -> Result<(), ExtensionsError> {
        if slot == 0 || slot > MAX_PINNED_EXTENSIONS {
            return Err(ExtensionsError::InvalidPinSlot {
                slot,
                max: MAX_PINNED_EXTENSIONS,
            });
        }
        if !self.catalog.extensions.contains_key(id) {
            return Err(ExtensionsError::ExtensionNotFound { id: id.to_owned() });
        }

        if let Some(existing_idx) = self.catalog.pinned.iter().position(|p| p == id) {
            let item = self.catalog.pinned.remove(existing_idx);
            let insert_idx = (slot - 1).min(self.catalog.pinned.len());
            self.catalog.pinned.insert(insert_idx, item);
            return self.save();
        }

        if self.catalog.pinned.len() >= MAX_PINNED_EXTENSIONS {
            return Err(ExtensionsError::PinnedLimitReached {
                max: MAX_PINNED_EXTENSIONS,
                current: self.catalog.pinned.clone(),
            });
        }

        let insert_idx = (slot - 1).min(self.catalog.pinned.len());
        self.catalog.pinned.insert(insert_idx, id.to_owned());
        self.save()
    }

    /// Explicitly replace an occupied 1-based pinned slot (`1..=MAX_PINNED_EXTENSIONS`) with `id`,
    /// returning the replaced extension ID (if that slot was occupied).
    pub fn replace_pinned_slot(
        &mut self,
        slot: usize,
        id: &str,
    ) -> Result<Option<String>, ExtensionsError> {
        if slot == 0 || slot > MAX_PINNED_EXTENSIONS {
            return Err(ExtensionsError::InvalidPinSlot {
                slot,
                max: MAX_PINNED_EXTENSIONS,
            });
        }
        if !self.catalog.extensions.contains_key(id) {
            return Err(ExtensionsError::ExtensionNotFound { id: id.to_owned() });
        }

        // Remove if already pinned elsewhere to avoid duplicates.
        self.catalog.pinned.retain(|p| p != id);
        let idx = slot - 1;
        let replaced = if idx < self.catalog.pinned.len() {
            let old = std::mem::replace(&mut self.catalog.pinned[idx], id.to_owned());
            Some(old)
        } else {
            self.catalog.pinned.push(id.to_owned());
            None
        };
        self.save()?;
        Ok(replaced)
    }

    /// Unpin an extension from the top bar. Returns `true` if it was previously pinned.
    pub fn unpin(&mut self, id: &str) -> Result<bool, ExtensionsError> {
        let before = self.catalog.pinned.len();
        self.catalog.pinned.retain(|p| p != id);
        let removed = self.catalog.pinned.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    /// Apply configured top-bar pins from `omasium-config`'s [`ExtensionsConfig`], honoring the
    /// hard `min(config.max_topbar_pins, MAX_PINNED_EXTENSIONS)` cap.
    pub fn apply_config_pins(&mut self, config: &ExtensionsConfig) -> Result<(), ExtensionsError> {
        let effective_cap = config.max_topbar_pins.min(MAX_PINNED_EXTENSIONS);
        if config.pinned.len() > effective_cap {
            return Err(ExtensionsError::PinnedLimitReached {
                max: effective_cap,
                current: config.pinned.clone(),
            });
        }
        let mut next_pins = Vec::with_capacity(config.pinned.len());
        for id in &config.pinned {
            if !self.catalog.extensions.contains_key(id) {
                return Err(ExtensionsError::ExtensionNotFound { id: id.clone() });
            }
            if !next_pins.contains(id) {
                next_pins.push(id.clone());
            }
        }
        self.catalog.pinned = next_pins;
        self.save()
    }

    /// Uninstall an extension from this profile, unpinning it and deleting any managed files
    /// under `<extensions_dir>/<id>/`.
    pub fn remove(&mut self, id: &str) -> Result<InstalledExtension, ExtensionsError> {
        let Some(removed) = self.catalog.extensions.remove(id) else {
            return Err(ExtensionsError::ExtensionNotFound { id: id.to_owned() });
        };
        self.catalog.pinned.retain(|p| p != id);

        let managed_root = self.extensions_dir.join(id);
        if managed_root.is_dir() {
            fs::remove_dir_all(&managed_root)
                .map_err(|err| ExtensionsError::io(&managed_root, err))?;
        }

        self.save()?;
        Ok(removed)
    }

    /// Detect dual-passkey-extension conflicts among currently enabled extensions in this profile.
    #[must_use]
    pub fn detect_passkey_conflicts(&self) -> Option<PasskeyConflict> {
        let candidates = self
            .catalog
            .extensions
            .values()
            .map(|ext| PasskeyCandidate {
                extension_id: &ext.id,
                name: &ext.name,
                enabled: ext.enabled,
                capabilities: &ext.capabilities,
            });
        detect_passkey_conflicts(&self.catalog.profile, candidates)
    }

    /// Build the CEF 158 launch specification ([`CefExtensionLaunchPlan`]) for this profile.
    ///
    /// Hard security invariant:
    /// - [`LaunchProfileKind::Private`] and [`LaunchProfileKind::AgentWorker`] ALWAYS return an
    ///   empty extension list and `disable_extensions = true`, regardless of what is installed or
    ///   enabled in the human profile catalog.
    /// - [`LaunchProfileKind::Human`] includes enabled unpacked extension directories in
    ///   deterministic ID-sorted order for `--load-extension` and `--disable-extensions-except`.
    pub fn build_cef_launch_plan(
        &self,
        profile_kind: LaunchProfileKind,
    ) -> Result<CefExtensionLaunchPlan, ExtensionsError> {
        match profile_kind {
            LaunchProfileKind::Private => {
                Ok(CefExtensionLaunchPlan::for_private(&self.catalog.profile))
            }
            LaunchProfileKind::AgentWorker => Ok(CefExtensionLaunchPlan::for_agent_worker(
                &self.catalog.profile,
            )),
            LaunchProfileKind::Human => {
                let mut extension_ids = Vec::new();
                let mut extension_dirs = Vec::new();

                // `BTreeMap` iteration is sorted by extension ID ascending.
                for (id, ext) in &self.catalog.extensions {
                    if !ext.enabled {
                        continue;
                    }
                    let path_str = ext.unpacked_dir.to_string_lossy();
                    if path_str.contains(',') {
                        return Err(ExtensionsError::InvalidExtensionPathForCef {
                            path: ext.unpacked_dir.clone(),
                        });
                    }
                    extension_ids.push(id.clone());
                    extension_dirs.push(ext.unpacked_dir.clone());
                }

                let disable_extensions = extension_dirs.is_empty();
                let passkey_conflict = self.detect_passkey_conflicts();

                Ok(CefExtensionLaunchPlan {
                    profile_kind: LaunchProfileKind::Human,
                    profile_name: self.catalog.profile.clone(),
                    disable_extensions,
                    extension_ids,
                    extension_dirs,
                    passkey_conflict,
                })
            }
        }
    }

    fn sync_disabled_marker(&self, id: &str, enabled: bool) -> Result<(), ExtensionsError> {
        let managed_root = self.extensions_dir.join(id);
        if !managed_root.is_dir() {
            return Ok(());
        }
        let marker = managed_root.join(".disabled");
        if enabled {
            if marker.exists() {
                fs::remove_file(&marker).map_err(|err| ExtensionsError::io(&marker, err))?;
            }
        } else if !marker.exists() {
            let mut file = open_private_file_create_new(&marker)?;
            file.write_all(b"disabled\n")
                .map_err(|err| ExtensionsError::io(&marker, err))?;
        }
        Ok(())
    }
}

fn validate_loaded_catalog(catalog: &ExtensionCatalog) -> Result<(), ExtensionsError> {
    if catalog.schema_version != CATALOG_SCHEMA_VERSION {
        return Err(ExtensionsError::InvalidManifest {
            detail: format!(
                "unsupported extensions.json schema_version {} (expected {CATALOG_SCHEMA_VERSION})",
                catalog.schema_version
            ),
        });
    }
    validate_profile_name(&catalog.profile)?;
    if catalog.pinned.len() > MAX_PINNED_EXTENSIONS {
        return Err(ExtensionsError::PinnedLimitReached {
            max: MAX_PINNED_EXTENSIONS,
            current: catalog.pinned.clone(),
        });
    }
    for id in catalog.extensions.keys() {
        validate_extension_id(id)?;
    }
    Ok(())
}

fn validate_profile_name(name: &str) -> Result<(), ExtensionsError> {
    if name.trim().is_empty() {
        return Err(ExtensionsError::InvalidProfileName {
            name: name.to_owned(),
            reason: "profile name must not be empty".to_owned(),
        });
    }
    if name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(ExtensionsError::InvalidProfileName {
            name: name.to_owned(),
            reason: "profile name contains forbidden path characters".to_owned(),
        });
    }
    Ok(())
}

fn sanitize_version_dir_segment(version: &str) -> Result<String, ExtensionsError> {
    let trimmed = version.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(ExtensionsError::InvalidVersion {
            raw: version.to_owned(),
            reason: "version string is not a safe directory name".to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

fn swap_version_dir(
    staged: &Path,
    dest: &Path,
    replace_existing: bool,
) -> Result<(), ExtensionsError> {
    if !dest.exists() {
        fs::rename(staged, dest).map_err(|err| ExtensionsError::io(dest, err))?;
        return Ok(());
    }
    if !replace_existing {
        return Err(ExtensionsError::TargetAlreadyExists {
            path: dest.to_path_buf(),
        });
    }
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let leaf = dest.file_name().and_then(|s| s.to_str()).unwrap_or("ver");
    let nonce = TMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    let backup = parent.join(format!(".backup-{leaf}-{}-{nonce}", std::process::id()));
    fs::rename(dest, &backup).map_err(|err| ExtensionsError::io(dest, err))?;
    if let Err(err) = fs::rename(staged, dest) {
        let _ = fs::rename(&backup, dest);
        return Err(ExtensionsError::io(dest, err));
    }
    let _ = fs::remove_dir_all(&backup);
    Ok(())
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---------------------------------------------------------------------------
// CEF 158 Launch Specification (`CefExtensionLaunchPlan`)
// ---------------------------------------------------------------------------

/// Security & lifecycle classification of the CEF 158 browser process being launched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchProfileKind {
    /// Persistent human profile (`Main`, `Studio`, etc.). One `omasium-cef` process per active profile.
    Human,
    /// Ephemeral Private / Incognito session (`cache_path = ""`, zero extensions).
    Private,
    /// Confined external agent worker (`app-omasium-agents.slice`, zero extensions).
    AgentWorker,
}

/// CEF 158 command-line switch specification for extension loading (`docs/phase-3-auth-extensions.md`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CefExtensionLaunchPlan {
    pub profile_kind: LaunchProfileKind,
    pub profile_name: String,
    /// When `true`, `--disable-extensions` is passed and zero extensions are loaded.
    pub disable_extensions: bool,
    /// Deterministic ID-sorted list of enabled extension IDs to load.
    pub extension_ids: Vec<String>,
    /// Unpacked extension directories corresponding 1:1 with `extension_ids`.
    pub extension_dirs: Vec<PathBuf>,
    /// Any detected dual-passkey-extension conflict in this profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passkey_conflict: Option<PasskeyConflict>,
}

impl CefExtensionLaunchPlan {
    /// Construct an unconditional zero-extension launch plan for a Private/Incognito context.
    #[must_use]
    pub fn for_private(profile_name: impl Into<String>) -> Self {
        Self {
            profile_kind: LaunchProfileKind::Private,
            profile_name: profile_name.into(),
            disable_extensions: true,
            extension_ids: Vec::new(),
            extension_dirs: Vec::new(),
            passkey_conflict: None,
        }
    }

    /// Construct an unconditional zero-extension launch plan for a confined agent worker process.
    #[must_use]
    pub fn for_agent_worker(profile_name: impl Into<String>) -> Self {
        Self {
            profile_kind: LaunchProfileKind::AgentWorker,
            profile_name: profile_name.into(),
            disable_extensions: true,
            extension_ids: Vec::new(),
            extension_dirs: Vec::new(),
            passkey_conflict: None,
        }
    }

    /// True if CEF `CefRequestContextSettings.cache_path` MUST be empty (`""`) for incognito isolation.
    #[must_use]
    pub const fn requires_empty_cache_path(&self) -> bool {
        matches!(self.profile_kind, LaunchProfileKind::Private)
    }

    /// Comma-separated extension directory list for `--load-extension` / `--disable-extensions-except`,
    /// or `None` when extensions are disabled.
    #[must_use]
    pub fn joined_extension_dirs(&self) -> Option<String> {
        if self.disable_extensions || self.extension_dirs.is_empty() {
            return None;
        }
        Some(
            self.extension_dirs
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    /// Structured `(switch_name, optional_value)` pairs for `CefCommandLine::append_switch*`.
    #[must_use]
    pub fn command_line_switches(&self) -> Vec<(String, Option<String>)> {
        if self.disable_extensions || self.extension_dirs.is_empty() {
            return vec![("disable-extensions".to_owned(), None)];
        }
        let Some(joined) = self.joined_extension_dirs() else {
            return vec![("disable-extensions".to_owned(), None)];
        };
        vec![
            ("load-extension".to_owned(), Some(joined.clone())),
            ("disable-extensions-except".to_owned(), Some(joined)),
        ]
    }

    /// Formatted `--flag` / `--flag=value` CLI arguments for spawning `omasium-cef`.
    #[must_use]
    pub fn cli_args(&self) -> Vec<String> {
        self.command_line_switches()
            .into_iter()
            .map(|(k, v)| match v {
                Some(val) => format!("--{k}={val}"),
                None => format!("--{k}"),
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Extension Version Comparison & Offline Update-Check Manifest Descriptor
// ---------------------------------------------------------------------------

/// Chromium extension version (1 to 4 dot-separated `u32` components).
///
/// Trailing zeros are normalized during comparison per Chromium's `base::Version` rules:
/// `"1.2"` equals `"1.2.0.0"`, and `"1.10.0"` is greater than `"1.2.9"`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExtensionVersion {
    raw: String,
    components: [u32; 4],
    component_count: u8,
}

impl ExtensionVersion {
    /// Original version string as parsed.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Normalized 4-component numeric tuple (`[major, minor, patch, build]`).
    #[must_use]
    pub const fn components(&self) -> [u32; 4] {
        self.components
    }
}

impl PartialEq for ExtensionVersion {
    fn eq(&self, other: &Self) -> bool {
        self.components == other.components
    }
}

impl Eq for ExtensionVersion {}

impl PartialOrd for ExtensionVersion {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExtensionVersion {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.components.cmp(&other.components)
    }
}

impl fmt::Display for ExtensionVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl FromStr for ExtensionVersion {
    type Err = ExtensionsError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ExtensionsError::InvalidVersion {
                raw: raw.to_owned(),
                reason: "version is empty".to_owned(),
            });
        }
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.is_empty() || parts.len() > 4 {
            return Err(ExtensionsError::InvalidVersion {
                raw: raw.to_owned(),
                reason: format!(
                    "expected 1..=4 dot-separated components, got {}",
                    parts.len()
                ),
            });
        }
        let mut components = [0u32; 4];
        for (idx, part) in parts.iter().enumerate() {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ExtensionsError::InvalidVersion {
                    raw: raw.to_owned(),
                    reason: format!("component `{part}` must be an unsigned decimal integer"),
                });
            }
            let val: u32 = part.parse().map_err(|_| ExtensionsError::InvalidVersion {
                raw: raw.to_owned(),
                reason: format!("component `{part}` overflows u32"),
            })?;
            components[idx] = val;
        }
        Ok(Self {
            raw: trimmed.to_owned(),
            components,
            component_count: parts.len() as u8,
        })
    }
}

/// Zero-cookie update-check request descriptor for Chrome Web Store or custom update XML endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckRequest {
    pub extension_id: String,
    pub current_version: String,
    pub endpoint_url: String,
    pub request_url: String,
    pub chromium_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_none_match: Option<String>,
    /// Always `false`: update checks send zero cookies and zero user-tracking identifiers.
    pub send_cookies: bool,
}

impl UpdateCheckRequest {
    /// Build an update-check request descriptor for an [`InstalledExtension`].
    ///
    /// Uses `ext.update_url` when present (must be `https://`), otherwise falls back to
    /// [`CHROME_WEB_STORE_UPDATE_URL`]. Performs no network I/O.
    pub fn for_extension(
        ext: &InstalledExtension,
        chromium_version: Option<&str>,
        if_none_match: Option<String>,
    ) -> Result<Self, ExtensionsError> {
        Self::new(
            &ext.id,
            &ext.version,
            ext.update_url.as_deref(),
            chromium_version,
            if_none_match,
        )
    }

    /// Build a zero-cookie update-check request descriptor from raw metadata.
    pub fn new(
        extension_id: &str,
        current_version: &str,
        custom_update_url: Option<&str>,
        chromium_version: Option<&str>,
        if_none_match: Option<String>,
    ) -> Result<Self, ExtensionsError> {
        validate_extension_id(extension_id)?;
        let parsed_ver = ExtensionVersion::from_str(current_version)?;
        let prod_ver = chromium_version.unwrap_or(DEFAULT_CHROMIUM_PROD_VERSION);

        let endpoint_raw = custom_update_url.unwrap_or(CHROME_WEB_STORE_UPDATE_URL);
        let mut url =
            Url::parse(endpoint_raw).map_err(|err| ExtensionsError::InvalidUpdateManifest {
                detail: format!("invalid update URL `{endpoint_raw}`: {err}"),
            })?;
        if url.scheme() != "https" {
            return Err(ExtensionsError::InvalidUpdateManifest {
                detail: format!("update URL `{endpoint_raw}` must use `https://`"),
            });
        }

        let x_param = format!("id={extension_id}&v={}&uc", parsed_ver.as_str());
        url.query_pairs_mut()
            .append_pair("response", "updatecheck")
            .append_pair("prodversion", prod_ver)
            .append_pair("acceptformat", "crx3")
            .append_pair("x", &x_param);

        Ok(Self {
            extension_id: extension_id.to_owned(),
            current_version: parsed_ver.as_str().to_owned(),
            endpoint_url: endpoint_raw.to_owned(),
            request_url: url.into(),
            chromium_version: prod_ver.to_owned(),
            if_none_match,
            send_cookies: false,
        })
    }
}

/// One `<app>` / `<updatecheck>` entry parsed from a Chrome Web Store or custom `<gupdate>` XML.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifestEntry {
    pub app_id: String,
    pub app_status: String,
    pub update_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codebase_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prod_version_min: Option<String>,
}

/// Evaluation outcome comparing an installed extension version against a parsed update manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateAvailability {
    UpToDate {
        current_version: String,
        remote_version: String,
    },
    UpdateAvailable {
        current_version: String,
        available_version: String,
        codebase_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hash_sha256: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prod_version_min: Option<String>,
    },
    NoUpdate {
        status: String,
    },
}

/// Parse an Omaha / Chrome Web Store `<gupdate protocol="2.0">` XML document (pure offline parser).
pub fn parse_update_manifest_xml(xml: &str) -> Result<Vec<UpdateManifestEntry>, ExtensionsError> {
    if xml.len() > 1024 * 1024 || xml.matches("xmlns").nth(256).is_some() {
        return Err(ExtensionsError::InvalidUpdateManifest {
            detail: "update XML exceeds input limits".to_owned(),
        });
    }
    let doc = roxmltree::Document::parse_with_options(
        xml,
        roxmltree::ParsingOptions {
            nodes_limit: 10_000,
            ..Default::default()
        },
    )
    .map_err(|err| ExtensionsError::InvalidUpdateManifest {
        detail: format!("failed to parse update XML: {err}"),
    })?;
    let root = doc.root_element();
    if root.tag_name().name() != "gupdate" {
        return Err(ExtensionsError::InvalidUpdateManifest {
            detail: format!(
                "expected root `<gupdate>` element, found `<{}>`",
                root.tag_name().name()
            ),
        });
    }

    let mut entries = Vec::new();
    for app in root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "app")
    {
        let app_id = app
            .attribute("appid")
            .ok_or_else(|| ExtensionsError::InvalidUpdateManifest {
                detail: "<app> element missing required `appid` attribute".to_owned(),
            })?
            .to_owned();
        validate_extension_id(&app_id)?;
        let app_status = app.attribute("status").unwrap_or("ok").to_owned();

        let updatecheck = app
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == "updatecheck");

        if let Some(uc) = updatecheck {
            let update_status = uc.attribute("status").unwrap_or("ok").to_owned();
            let version = uc.attribute("version").map(str::to_owned);
            let codebase_url = uc.attribute("codebase").map(str::to_owned);
            let hash_sha256 = uc.attribute("hash_sha256").map(str::to_owned);
            let prod_version_min = uc.attribute("prodversionmin").map(str::to_owned);
            entries.push(UpdateManifestEntry {
                app_id,
                app_status,
                update_status,
                version,
                codebase_url,
                hash_sha256,
                prod_version_min,
            });
        } else {
            entries.push(UpdateManifestEntry {
                app_id,
                app_status,
                update_status: "missing_updatecheck".to_owned(),
                version: None,
                codebase_url: None,
                hash_sha256: None,
                prod_version_min: None,
            });
        }
    }

    Ok(entries)
}

/// Evaluate whether an [`UpdateManifestEntry`] offers a newer version than `current_version`.
pub fn evaluate_update_entry(
    current_version: &ExtensionVersion,
    entry: &UpdateManifestEntry,
) -> Result<UpdateAvailability, ExtensionsError> {
    if entry.app_status != "ok" {
        return Ok(UpdateAvailability::NoUpdate {
            status: entry.app_status.clone(),
        });
    }
    if entry.update_status.eq_ignore_ascii_case("noupdate") {
        return Ok(UpdateAvailability::NoUpdate {
            status: entry.update_status.clone(),
        });
    }
    if entry.update_status != "ok" {
        return Ok(UpdateAvailability::NoUpdate {
            status: entry.update_status.clone(),
        });
    }

    let Some(remote_raw) = entry.version.as_deref() else {
        return Err(ExtensionsError::InvalidUpdateManifest {
            detail: format!("`<updatecheck>` for `{}` missing `version`", entry.app_id),
        });
    };
    let remote_ver = ExtensionVersion::from_str(remote_raw)?;

    if remote_ver <= *current_version {
        return Ok(UpdateAvailability::UpToDate {
            current_version: current_version.as_str().to_owned(),
            remote_version: remote_ver.as_str().to_owned(),
        });
    }

    let Some(codebase) = entry.codebase_url.as_deref() else {
        return Err(ExtensionsError::InvalidUpdateManifest {
            detail: format!(
                "`<updatecheck>` for `{}` missing `codebase` URL",
                entry.app_id
            ),
        });
    };
    let parsed_codebase =
        Url::parse(codebase).map_err(|err| ExtensionsError::InvalidUpdateManifest {
            detail: format!("invalid codebase URL `{codebase}`: {err}"),
        })?;
    if parsed_codebase.scheme() != "https" {
        return Err(ExtensionsError::InvalidUpdateManifest {
            detail: format!("codebase URL `{codebase}` must use `https://`"),
        });
    }

    Ok(UpdateAvailability::UpdateAvailable {
        current_version: current_version.as_str().to_owned(),
        available_version: remote_ver.as_str().to_owned(),
        codebase_url: codebase.to_owned(),
        hash_sha256: entry.hash_sha256.clone(),
        prod_version_min: entry.prod_version_min.clone(),
    })
}
