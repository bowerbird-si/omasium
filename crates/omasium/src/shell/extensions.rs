//! Live per-profile MV3 Extensions manager & Top Bar pinned badge controller
//! backed by `omasium-extensions` (`BWB-1673`, `docs/auth-extensions.md`).
//!
//! Hard invariants enforced here:
//! - Default 0 pinned top-bar extensions; hard cap [`MAX_PINNED_EXTENSIONS`] (`2`).
//! - Unconditional zero extensions in Private / Incognito workspaces.
//! - Native messaging hosts projected into `<root_cache_path>/NativeMessagingHosts/`.
//! - Dual-passkey-extension `"world": "MAIN"` conflict detection surfaced live in `About`.

use std::env;
use std::path::{Path, PathBuf};

use omasium_extensions::{
    CefExtensionLaunchPlan, InstallSource, LaunchProfileKind, MAX_PINNED_EXTENSIONS,
    ProfileExtensionRegistry, SiteAccessMode, UnpackLimits, extension_id_from_manifest_key,
    load_manifest_from_dir,
};

/// Compact badge descriptor rendered left of `◨` in the Top Bar (0..=2 slots max).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinnedExtensionBadge {
    pub id: String,
    pub name: String,
    pub short_label: String,
    pub popup_url: Option<String>,
    pub enabled: bool,
}

/// Summary of one installed extension shown in `Right Panel → About → Extensions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionRowSummary {
    pub id: String,
    pub name: String,
    pub version: String,
    pub enabled: bool,
    pub pinned: bool,
    pub site_access: SiteAccessMode,
    pub popup_url: Option<String>,
    pub is_passkey_capable: bool,
}

/// Full read-only snapshot rendered by `Right Panel → About → Extensions`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionsSnapshot {
    pub profile_key: String,
    pub is_private: bool,
    pub items: Vec<ExtensionRowSummary>,
    pub pinned_count: usize,
    pub max_pinned: usize,
    pub passkey_conflict: Option<String>,
    pub restart_required: bool,
    pub native_hosts_projected: usize,
    pub last_error: Option<String>,
}

/// Live per-profile extension catalog manager owned by [`crate::Shell`].
#[derive(Clone, Debug)]
pub struct ExtensionsManager {
    base_dir: PathBuf,
    profile_key: String,
    registry: ProfileExtensionRegistry,
    restart_required: bool,
    native_hosts_projected: usize,
    last_error: Option<String>,
}

impl ExtensionsManager {
    /// Open or initialize the profile-scoped extension manager under XDG data dir.
    #[must_use]
    pub fn open_default(profile_key: &str) -> Self {
        let base_dir = default_extensions_root();
        Self::open_at(base_dir, profile_key)
    }

    /// Open or initialize at an explicit base directory (deterministic for tests).
    #[must_use]
    pub fn open_at(base_dir: PathBuf, profile_key: &str) -> Self {
        let safe_key = sanitize_profile_key(profile_key);
        let dir = base_dir.join(&safe_key);
        let registry = ProfileExtensionRegistry::open(&safe_key, &dir).unwrap_or_else(|_| {
            ProfileExtensionRegistry::open("default", base_dir.join("default"))
                .expect("fallback default extension registry must initialize")
        });
        Self {
            base_dir,
            profile_key: safe_key,
            registry,
            restart_required: false,
            native_hosts_projected: 0,
            last_error: None,
        }
    }

    /// Switch the active registry when the user switches to a workspace with a different profile.
    pub fn switch_profile(&mut self, profile_key: &str) {
        let safe_key = sanitize_profile_key(profile_key);
        if self.profile_key == safe_key {
            return;
        }
        let dir = self.base_dir.join(&safe_key);
        if let Ok(reg) = ProfileExtensionRegistry::open(&safe_key, &dir) {
            self.profile_key = safe_key;
            self.registry = reg;
            self.last_error = None;
        }
    }

    /// Install an extension from either a signed `.crx` archive OR an unpacked local directory
    /// containing `manifest.json`.
    pub fn install_from_path(&mut self, raw_path: &str) -> Result<String, String> {
        let expanded = expand_user_path(raw_path.trim());
        if expanded.as_os_str().is_empty() {
            let msg = "Enter a path to an unpacked extension folder or .crx file".to_owned();
            self.last_error = Some(msg.clone());
            return Err(msg);
        }
        if !expanded.exists() {
            let msg = format!("Path not found: {}", expanded.display());
            self.last_error = Some(msg.clone());
            return Err(msg);
        }

        let res: Result<String, String> = if expanded.is_dir() {
            let manifest = load_manifest_from_dir(&expanded).map_err(|e| e.to_string())?;
            let id = manifest
                .key
                .as_deref()
                .and_then(|k| extension_id_from_manifest_key(k).ok())
                .unwrap_or_else(|| deterministic_unpacked_extension_id(&expanded));
            let canonical = expanded.canonicalize().unwrap_or(expanded);
            let installed = self
                .registry
                .register_unpacked(&id, canonical, InstallSource::UnpackedLocal)
                .map_err(|e| e.to_string())?;
            Ok(format!("{} v{}", installed.name, installed.version))
        } else {
            let installed = self
                .registry
                .install_crx3_file(
                    &expanded,
                    None,
                    InstallSource::CrxFile,
                    &UnpackLimits::default(),
                )
                .map_err(|e| e.to_string())?;
            Ok(format!("{} v{}", installed.name, installed.version))
        };

        match res {
            Ok(label) => {
                self.restart_required = true;
                self.last_error = None;
                Ok(label)
            }
            Err(err) => {
                self.last_error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Enable or disable an installed extension.
    pub fn toggle_enabled(&mut self, id: &str) -> Result<bool, String> {
        let next = !self.registry.get(id).is_some_and(|e| e.enabled);
        self.registry
            .set_enabled(id, next)
            .map_err(|e| e.to_string())?;
        self.restart_required = true;
        self.last_error = None;
        Ok(next)
    }

    /// Pin or unpin an extension on the Top Bar (strictly honoring `MAX_PINNED_EXTENSIONS = 2`).
    pub fn toggle_pinned(&mut self, id: &str) -> Result<bool, String> {
        if self.registry.pinned_ids().iter().any(|p| p == id) {
            self.registry.unpin(id).map_err(|e| e.to_string())?;
            self.last_error = None;
            return Ok(false);
        }
        match self.registry.pin(id) {
            Ok(_) => {
                self.last_error = None;
                Ok(true)
            }
            Err(err) => {
                let msg = format!(
                    "Top bar holds at most {MAX_PINNED_EXTENSIONS} pinned extensions ({err})"
                );
                self.last_error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Cycle per-site host access mode (`AllSites -> ThisSite -> OnClick -> AllSites`).
    pub fn cycle_site_access(
        &mut self,
        id: &str,
        active_host: Option<&str>,
    ) -> Result<SiteAccessMode, String> {
        let current = self
            .registry
            .get(id)
            .map(|e| e.site_access)
            .ok_or_else(|| format!("Unknown extension {id}"))?;
        let next = match current {
            SiteAccessMode::AllSites => SiteAccessMode::ThisSite,
            SiteAccessMode::ThisSite => SiteAccessMode::OnClick,
            SiteAccessMode::OnClick => SiteAccessMode::AllSites,
        };
        let allowed_sites = match (next, active_host) {
            (SiteAccessMode::ThisSite, Some(host)) if !host.is_empty() => vec![host.to_owned()],
            _ => Vec::new(),
        };
        self.registry
            .set_site_access(id, next, allowed_sites)
            .map_err(|e| e.to_string())?;
        self.last_error = None;
        Ok(next)
    }

    /// Uninstall an extension from this profile.
    pub fn remove(&mut self, id: &str) -> Result<String, String> {
        let removed = self.registry.remove(id).map_err(|e| e.to_string())?;
        self.restart_required = true;
        self.last_error = None;
        Ok(removed.name)
    }

    /// Clear the restart-required badge after the CEF engine host has been relaunched.
    pub fn clear_restart_required(&mut self) {
        self.restart_required = false;
    }

    /// Record the number of projected native messaging hosts discovered at host startup.
    pub fn set_native_hosts_projected(&mut self, count: usize) {
        self.native_hosts_projected = count;
    }

    /// Build the CEF 158 extension launch plan (ALWAYS disabled in Private workspaces).
    #[must_use]
    pub fn build_cef_launch_plan(&self, is_private: bool) -> CefExtensionLaunchPlan {
        let kind = if is_private {
            LaunchProfileKind::Private
        } else {
            LaunchProfileKind::Human
        };
        self.registry
            .build_cef_launch_plan(kind)
            .unwrap_or_else(|_| CefExtensionLaunchPlan::for_private(&self.profile_key))
    }

    /// Top-bar pinned extension badges (0..=2 max; ALWAYS empty in Private workspaces).
    #[must_use]
    pub fn pinned_badges(&self, is_private: bool) -> Vec<PinnedExtensionBadge> {
        if is_private {
            return Vec::new();
        }
        self.registry
            .pinned_extensions()
            .into_iter()
            .take(MAX_PINNED_EXTENSIONS)
            .map(|ext| PinnedExtensionBadge {
                id: ext.id.clone(),
                name: ext.name.clone(),
                short_label: compact_extension_monogram(&ext.name),
                popup_url: ext.popup_url(),
                enabled: ext.enabled,
            })
            .collect()
    }

    /// Produce an immutable snapshot for `Right Panel → About → Extensions`.
    #[must_use]
    pub fn snapshot(&self, is_private: bool) -> ExtensionsSnapshot {
        let pinned_ids = self.registry.pinned_ids();
        let items: Vec<ExtensionRowSummary> = self
            .registry
            .extensions()
            .values()
            .map(|ext| ExtensionRowSummary {
                id: ext.id.clone(),
                name: ext.name.clone(),
                version: ext.version.clone(),
                enabled: ext.enabled,
                pinned: pinned_ids.iter().any(|p| p == &ext.id),
                site_access: ext.site_access,
                popup_url: ext.popup_url(),
                is_passkey_capable: ext.capabilities.passkey_capable,
            })
            .collect();
        let passkey_conflict = self
            .registry
            .detect_passkey_conflicts()
            .map(|c| c.warning_message);

        ExtensionsSnapshot {
            profile_key: self.profile_key.clone(),
            is_private,
            items,
            pinned_count: pinned_ids.len(),
            max_pinned: MAX_PINNED_EXTENSIONS,
            passkey_conflict,
            restart_required: self.restart_required,
            native_hosts_projected: self.native_hosts_projected,
            last_error: self.last_error.clone(),
        }
    }
}

/// Concise human label for [`SiteAccessMode`].
#[must_use]
pub const fn site_access_label(mode: SiteAccessMode) -> &'static str {
    match mode {
        SiteAccessMode::AllSites => "All sites",
        SiteAccessMode::ThisSite => "This site",
        SiteAccessMode::OnClick => "On click",
    }
}

fn default_extensions_root() -> PathBuf {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return p.join("omasium").join("extensions");
        }
    }
    env::home_dir()
        .map(|h| h.join(".local/share/omasium/extensions"))
        .unwrap_or_else(|| PathBuf::from("/tmp/omasium-extensions"))
}

fn sanitize_profile_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "default".to_owned();
    }
    let clean: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        "default".to_owned()
    } else {
        clean
    }
}

fn expand_user_path(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = env::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Deterministically derive a valid 32-character Chrome extension ID (`a..=p`) from an unpacked
/// directory path when `manifest.json` omits an explicit public `"key"`.
fn deterministic_unpacked_extension_id(path: &Path) -> String {
    let input = path.to_string_lossy();
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in input.as_bytes() {
        h1 ^= u64::from(b);
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= u64::from(b).wrapping_add(0x9e37_79b9_7f4a_7c15);
    }
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&h1.to_be_bytes());
    bytes[8..].copy_from_slice(&h2.to_be_bytes());
    let mut id = String::with_capacity(32);
    for byte in bytes {
        id.push((b'a' + (byte >> 4)) as char);
        id.push((b'a' + (byte & 0x0f)) as char);
    }
    id
}

fn compact_extension_monogram(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    if words.len() >= 2 {
        let a = words[0].chars().next().unwrap_or('E');
        let b = words[1].chars().next().unwrap_or('X');
        return format!("{}{}", a.to_ascii_uppercase(), b.to_ascii_uppercase());
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap_or('E').to_ascii_uppercase();
    match chars.next() {
        Some(second) if second.is_ascii_alphanumeric() => format!("{first}{second}"),
        _ => first.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_test_extension(dir: &Path, name: &str) {
        fs::create_dir_all(dir).unwrap();
        let manifest = format!(
            r#"{{"manifest_version": 3, "name": "{name}", "version": "1.2.0", "action": {{"default_popup": "popup.html"}}}}"#
        );
        fs::write(dir.join("manifest.json"), manifest).unwrap();
    }

    #[test]
    fn extensions_manager_enforces_zero_default_max_two_pins_and_private_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut mgr = ExtensionsManager::open_at(tmp.path().join("reg"), "main");

        assert!(mgr.pinned_badges(false).is_empty());

        let e1 = tmp.path().join("ext1");
        let e2 = tmp.path().join("ext2");
        let e3 = tmp.path().join("ext3");
        write_test_extension(&e1, "Alpha Vault");
        write_test_extension(&e2, "Beta Blocker");
        write_test_extension(&e3, "Gamma Helper");

        mgr.install_from_path(&e1.to_string_lossy()).unwrap();
        mgr.install_from_path(&e2.to_string_lossy()).unwrap();
        mgr.install_from_path(&e3.to_string_lossy()).unwrap();

        let snap = mgr.snapshot(false);
        assert_eq!(snap.items.len(), 3);
        assert_eq!(snap.pinned_count, 0);
        assert!(snap.restart_required);

        let ids: Vec<String> = snap.items.iter().map(|i| i.id.clone()).collect();
        assert!(mgr.toggle_pinned(&ids[0]).unwrap());
        assert!(mgr.toggle_pinned(&ids[1]).unwrap());
        assert!(mgr.toggle_pinned(&ids[2]).is_err());

        assert_eq!(mgr.pinned_badges(false).len(), 2);
        assert!(mgr.pinned_badges(true).is_empty());

        let human_plan = mgr.build_cef_launch_plan(false);
        assert!(!human_plan.disable_extensions);
        assert_eq!(human_plan.extension_dirs.len(), 3);

        let private_plan = mgr.build_cef_launch_plan(true);
        assert!(private_plan.disable_extensions);
        assert!(private_plan.extension_dirs.is_empty());

        // Cycle site access cleanly.
        assert_eq!(
            mgr.cycle_site_access(&ids[0], Some("example.com")).unwrap(),
            SiteAccessMode::ThisSite
        );
        assert_eq!(
            mgr.cycle_site_access(&ids[0], Some("example.com")).unwrap(),
            SiteAccessMode::OnClick
        );
        assert_eq!(
            mgr.cycle_site_access(&ids[0], Some("example.com")).unwrap(),
            SiteAccessMode::AllSites
        );
    }
}
