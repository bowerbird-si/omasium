//! MV3/MV2 `manifest.json` parser, `__MSG_*__` default-locale resolution,
//! extension capability classification, and dual-passkey-extension conflict detector
//! (`BWB-1671`, `BWB-1673`, `docs/auth-extensions.md` §4.1, `docs/phase-3-auth-extensions.md`).

use crate::error::ExtensionsError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path};

/// Maximum JS file size scanned when inspecting `"world": "MAIN"` content scripts for
/// `navigator.credentials` interception (4 MiB per script).
const MAX_MAIN_WORLD_SCRIPT_SCAN_BYTES: u64 = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Manifest Data Model
// ---------------------------------------------------------------------------

/// Icon specification inside `action.default_icon`, `browser_action.default_icon`, or `icons`.
///
/// Chromium accepts either a single path string (`"icon.png"`) or a map of pixel sizes to paths
/// (`{ "16": "icons/16.png", "32": "icons/32.png" }`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IconSpec {
    Single(String),
    Sized(BTreeMap<String, String>),
    #[default]
    None,
}

impl IconSpec {
    /// Returns true if no icon path is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Single(p) => p.is_empty(),
            Self::Sized(map) => map.is_empty(),
            Self::None => true,
        }
    }

    /// Select the icon path closest to `preferred_px`, preferring sizes `>= preferred_px`.
    #[must_use]
    pub fn best_for_size(&self, preferred_px: u32) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Single(path) => (!path.is_empty()).then_some(path.as_str()),
            Self::Sized(map) => select_best_sized_icon(map, preferred_px),
        }
    }
}

fn select_best_sized_icon(map: &BTreeMap<String, String>, preferred_px: u32) -> Option<&str> {
    if map.is_empty() {
        return None;
    }
    let mut parsed: Vec<(u32, &str)> = map
        .iter()
        .filter_map(|(k, v)| {
            if v.is_empty() {
                return None;
            }
            let px = k.trim().parse::<u32>().ok()?;
            Some((px, v.as_str()))
        })
        .collect();
    if parsed.is_empty() {
        return map.values().find(|v| !v.is_empty()).map(String::as_str);
    }
    parsed.sort_by_key(|(px, _)| *px);
    // Pick smallest icon >= preferred_px, otherwise largest available icon.
    if let Some((_, path)) = parsed.iter().find(|(px, _)| *px >= preferred_px) {
        return Some(*path);
    }
    parsed.last().map(|(_, path)| *path)
}

/// `action` (MV3) or `browser_action` (MV2) manifest section.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_popup: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_title: Option<String>,
    #[serde(default)]
    pub default_icon: IconSpec,
}

/// `background` manifest section (MV3 `service_worker` or legacy MV2 `scripts`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_worker: Option<String>,
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub worker_type: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<String>,
}

/// Platform-specific or default keyboard shortcut declaration inside `commands`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandSuggestedKey {
    Simple(String),
    ByPlatform {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        linux: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mac: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        windows: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        chromeos: Option<String>,
    },
    #[default]
    None,
}

impl CommandSuggestedKey {
    /// Resolve the preferred shortcut string on Linux (falling back to `default`).
    #[must_use]
    pub fn for_linux(&self) -> Option<&str> {
        match self {
            Self::Simple(s) => (!s.is_empty()).then_some(s.as_str()),
            Self::ByPlatform { linux, default, .. } => linux
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| default.as_deref().filter(|s| !s.is_empty())),
            Self::None => None,
        }
    }
}

/// One entry in `manifest.commands`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandManifest {
    #[serde(default)]
    pub suggested_key: CommandSuggestedKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub global: bool,
}

/// Execution world of a content script (`ISOLATED` by default, or `MAIN`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ContentScriptWorld {
    #[default]
    Isolated,
    Main,
}

fn deserialize_content_script_world<'de, D>(deserializer: D) -> Result<ContentScriptWorld, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref() {
        None => Ok(ContentScriptWorld::Isolated),
        Some(raw) if raw.eq_ignore_ascii_case("MAIN") => Ok(ContentScriptWorld::Main),
        Some(raw) if raw.eq_ignore_ascii_case("ISOLATED") => Ok(ContentScriptWorld::Isolated),
        Some(other) => Err(serde::de::Error::custom(format!(
            "unsupported content_scripts world `{other}` (expected `ISOLATED` or `MAIN`)"
        ))),
    }
}

/// One entry in `manifest.content_scripts`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentScriptManifest {
    #[serde(default)]
    pub matches: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_matches: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub js: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub css: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_at: Option<String>,
    #[serde(default)]
    pub all_frames: bool,
    #[serde(default, deserialize_with = "deserialize_content_script_world")]
    pub world: ContentScriptWorld,
}

/// Normalized `web_accessible_resources` entry (supports both MV3 object rules and MV2 string arrays).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebAccessibleResource {
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extension_ids: Vec<String>,
    #[serde(default)]
    pub use_dynamic_url: bool,
}

fn deserialize_web_accessible_resources<'de, D>(
    deserializer: D,
) -> Result<Vec<WebAccessibleResource>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: Option<Vec<Value>> = Option::deserialize(deserializer)?;
    let Some(items) = raw else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut mv2_strings = Vec::new();
    for item in items {
        match item {
            Value::String(s) => mv2_strings.push(s),
            Value::Object(_) => {
                let rule: WebAccessibleResource =
                    serde_json::from_value(item).map_err(serde::de::Error::custom)?;
                out.push(rule);
            }
            other => {
                return Err(serde::de::Error::custom(format!(
                    "unexpected element in web_accessible_resources: {other}"
                )));
            }
        }
    }
    if !mv2_strings.is_empty() {
        out.push(WebAccessibleResource {
            resources: mv2_strings,
            matches: Vec::new(),
            extension_ids: Vec::new(),
            use_dynamic_url: false,
        });
    }
    Ok(out)
}

/// `externally_connectable` manifest declaration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternallyConnectable {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<String>,
    #[serde(default)]
    pub accepts_tls_channel_id: bool,
}

/// Parsed Chromium MV3 (or legacy MV2) `manifest.json` representation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    pub manifest_version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_name: Option<String>,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_action: Option<ActionManifest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub icons: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<BackgroundManifest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_host_permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub commands: BTreeMap<String, CommandManifest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_scripts: Vec<ContentScriptManifest>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_web_accessible_resources"
    )]
    pub web_accessible_resources: Vec<WebAccessibleResource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub externally_connectable: Option<ExternallyConnectable>,
}

impl ExtensionManifest {
    /// Returns true if this manifest targets Manifest V3.
    #[must_use]
    pub const fn is_mv3(&self) -> bool {
        self.manifest_version == 3
    }

    /// Returns the effective toolbar action popup path (`action.default_popup` or legacy
    /// `browser_action.default_popup`).
    #[must_use]
    pub fn effective_popup(&self) -> Option<&str> {
        self.action
            .as_ref()
            .and_then(|a| a.default_popup.as_deref())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.browser_action
                    .as_ref()
                    .and_then(|a| a.default_popup.as_deref())
                    .filter(|s| !s.is_empty())
            })
    }

    /// Returns the effective toolbar action title, falling back to `manifest.name`.
    #[must_use]
    pub fn effective_action_title(&self) -> &str {
        self.action
            .as_ref()
            .and_then(|a| a.default_title.as_deref())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.browser_action
                    .as_ref()
                    .and_then(|a| a.default_title.as_deref())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(&self.name)
    }

    /// Returns the best available icon path for `preferred_px` (checks `action.default_icon`,
    /// `browser_action.default_icon`, and finally top-level `icons`).
    #[must_use]
    pub fn effective_icon(&self, preferred_px: u32) -> Option<&str> {
        self.action
            .as_ref()
            .and_then(|a| a.default_icon.best_for_size(preferred_px))
            .or_else(|| {
                self.browser_action
                    .as_ref()
                    .and_then(|a| a.default_icon.best_for_size(preferred_px))
            })
            .or_else(|| select_best_sized_icon(&self.icons, preferred_px))
    }

    /// Returns all effective host match patterns (`host_permissions` plus legacy MV2 URL patterns
    /// embedded inside `permissions`), deduplicated in declaration order.
    #[must_use]
    pub fn effective_host_permissions(&self) -> Vec<String> {
        let mut out = Vec::new();
        for pat in &self.host_permissions {
            if !out.contains(pat) {
                out.push(pat.clone());
            }
        }
        for perm in &self.permissions {
            if is_host_match_pattern(perm) && !out.contains(perm) {
                out.push(perm.clone());
            }
        }
        out
    }

    /// Returns API permissions excluding legacy MV2 host match patterns.
    #[must_use]
    pub fn api_permissions(&self) -> Vec<String> {
        self.permissions
            .iter()
            .filter(|p| !is_host_match_pattern(p))
            .cloned()
            .collect()
    }

    /// Returns true if the extension declares the `nativeMessaging` permission.
    #[must_use]
    pub fn uses_native_messaging(&self) -> bool {
        self.permissions.iter().any(|p| p == "nativeMessaging")
            || self
                .optional_permissions
                .iter()
                .any(|p| p == "nativeMessaging")
    }
}

fn is_host_match_pattern(pattern: &str) -> bool {
    pattern == "<all_urls>" || pattern.contains("://")
}

// ---------------------------------------------------------------------------
// Parsing & `__MSG_*__` default-locale resolution
// ---------------------------------------------------------------------------

/// Parse a `manifest.json` string without resolving `_locales/` placeholders.
pub fn parse_manifest_str(raw: &str) -> Result<ExtensionManifest, ExtensionsError> {
    let cleaned = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let manifest: ExtensionManifest =
        serde_json::from_str(cleaned).map_err(|err| ExtensionsError::json("manifest.json", err))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Load and parse `<unpacked_dir>/manifest.json`, resolving `__MSG_*__` placeholders from
/// `<unpacked_dir>/_locales/<default_locale>/messages.json` when present.
pub fn load_manifest_from_dir(unpacked_dir: &Path) -> Result<ExtensionManifest, ExtensionsError> {
    let manifest_path = unpacked_dir.join("manifest.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|err| ExtensionsError::io(&manifest_path, err))?;
    let mut manifest = parse_manifest_str(&raw)?;

    if let Some(locale) = manifest.default_locale.clone()
        && let Some(messages) = load_locale_messages(unpacked_dir, &locale)?
    {
        resolve_manifest_messages(&mut manifest, &messages);
    }

    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn validate_manifest(manifest: &ExtensionManifest) -> Result<(), ExtensionsError> {
    if manifest.manifest_version != 2 && manifest.manifest_version != 3 {
        return Err(ExtensionsError::InvalidManifest {
            detail: format!(
                "unsupported `manifest_version` {} (expected 3, or legacy 2)",
                manifest.manifest_version
            ),
        });
    }
    if manifest.name.trim().is_empty() {
        return Err(ExtensionsError::InvalidManifest {
            detail: "manifest `name` must not be empty".to_owned(),
        });
    }
    if manifest.version.trim().is_empty() {
        return Err(ExtensionsError::InvalidManifest {
            detail: "manifest `version` must not be empty".to_owned(),
        });
    }
    Ok(())
}

/// Load `_locales/<locale>/messages.json` into a lowercased-key message map.
///
/// Returns `Ok(None)` if `_locales` or the requested locale directory does not exist.
pub fn load_locale_messages(
    unpacked_dir: &Path,
    default_locale: &str,
) -> Result<Option<BTreeMap<String, String>>, ExtensionsError> {
    let trimmed = default_locale.trim();
    if trimmed.is_empty() || !is_safe_locale_name(trimmed) {
        return Err(ExtensionsError::InvalidManifest {
            detail: format!("unsafe `default_locale` value `{default_locale}`"),
        });
    }

    let locales_dir = unpacked_dir.join("_locales");
    if !locales_dir.is_dir() {
        return Ok(None);
    }

    // Try exact match first, then underscore/hyphen variants, then primary language subtag.
    let mut candidates = vec![trimmed.to_owned()];
    let swapped = if trimmed.contains('-') {
        trimmed.replace('-', "_")
    } else if trimmed.contains('_') {
        trimmed.replace('_', "-")
    } else {
        String::new()
    };
    if !swapped.is_empty() && !candidates.contains(&swapped) {
        candidates.push(swapped);
    }
    if let Some(primary) = trimmed.split(['_', '-']).next()
        && !primary.is_empty()
        && primary != trimmed
        && !candidates.iter().any(|c| c == primary)
    {
        candidates.push(primary.to_owned());
    }

    let mut messages_path = None;
    for candidate in candidates {
        let p = locales_dir.join(&candidate).join("messages.json");
        if p.is_file() {
            messages_path = Some(p);
            break;
        }
    }

    let Some(path) = messages_path else {
        return Ok(None);
    };

    let raw = fs::read_to_string(&path).map_err(|err| ExtensionsError::io(&path, err))?;
    let map = parse_locale_messages_str(&raw)?;
    Ok(Some(map))
}

/// Parse a Chromium `_locales/<lang>/messages.json` string into a case-insensitive (lowercased)
/// key -> message map.
pub fn parse_locale_messages_str(raw: &str) -> Result<BTreeMap<String, String>, ExtensionsError> {
    let cleaned = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let val: Value =
        serde_json::from_str(cleaned).map_err(|err| ExtensionsError::json("messages.json", err))?;
    let Some(obj) = val.as_object() else {
        return Err(ExtensionsError::InvalidManifest {
            detail: "locale `messages.json` root must be a JSON object".to_owned(),
        });
    };

    let mut out = BTreeMap::new();
    for (key, entry) in obj {
        if let Some(message) = entry.get("message").and_then(Value::as_str) {
            out.insert(key.to_ascii_lowercase(), message.to_owned());
        }
    }
    Ok(out)
}

/// Resolve all `__MSG_<key>__` tokens in a string using a lowercased Chromium messages map.
#[must_use]
pub fn resolve_i18n_string(input: &str, messages: &BTreeMap<String, String>) -> String {
    if !input.contains("__MSG_") {
        return input.to_owned();
    }

    let mut result = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("__MSG_") {
        result.push_str(&rest[..start]);
        let after_prefix = &rest[start + 6..];
        if let Some(end) = after_prefix.find("__") {
            let key = &after_prefix[..end];
            if !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'@')
                && let Some(replacement) = messages.get(&key.to_ascii_lowercase())
            {
                result.push_str(replacement);
                rest = &after_prefix[end + 2..];
                continue;
            }
        }
        // Unresolved or malformed placeholder: preserve literal `__MSG_` and keep scanning.
        result.push_str("__MSG_");
        rest = after_prefix;
    }

    result.push_str(rest);
    result
}

/// Resolve `__MSG_*__` placeholders across every user-visible field of an [`ExtensionManifest`].
pub fn resolve_manifest_messages(
    manifest: &mut ExtensionManifest,
    messages: &BTreeMap<String, String>,
) {
    manifest.name = resolve_i18n_string(&manifest.name, messages);
    if let Some(short) = &mut manifest.short_name {
        *short = resolve_i18n_string(short, messages);
    }
    if let Some(desc) = &mut manifest.description {
        *desc = resolve_i18n_string(desc, messages);
    }
    if let Some(action) = &mut manifest.action
        && let Some(title) = &mut action.default_title
    {
        *title = resolve_i18n_string(title, messages);
    }
    if let Some(action) = &mut manifest.browser_action
        && let Some(title) = &mut action.default_title
    {
        *title = resolve_i18n_string(title, messages);
    }
    for cmd in manifest.commands.values_mut() {
        if let Some(desc) = &mut cmd.description {
            *desc = resolve_i18n_string(desc, messages);
        }
    }
}

fn is_safe_locale_name(locale: &str) -> bool {
    !locale.is_empty()
        && locale
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

// ---------------------------------------------------------------------------
// Password Manager / Passkey Capability Model & Dual-Passkey Conflict Guard
// ---------------------------------------------------------------------------

/// Well-known password-manager / passkey Chrome Web Store extensions (`docs/auth-extensions.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnownPasswordManager {
    OnePassword,
    Bitwarden,
    ProtonPass,
    KeePassXcBrowser,
    Dashlane,
    NordPass,
}

impl KnownPasswordManager {
    /// Human-friendly display label.
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::OnePassword => "1Password",
            Self::Bitwarden => "Bitwarden",
            Self::ProtonPass => "Proton Pass",
            Self::KeePassXcBrowser => "KeePassXC-Browser",
            Self::Dashlane => "Dashlane",
            Self::NordPass => "NordPass",
        }
    }

    /// Whether this vendor's MV3 extension is known to intercept WebAuthn/passkeys in page
    /// `"world": "MAIN"` scripts.
    #[must_use]
    pub const fn supports_extension_passkeys(self) -> bool {
        matches!(
            self,
            Self::OnePassword
                | Self::Bitwarden
                | Self::ProtonPass
                | Self::KeePassXcBrowser
                | Self::Dashlane
                | Self::NordPass
        )
    }

    /// Classify a 32-char Chrome Web Store extension ID if it is a known password manager.
    #[must_use]
    pub fn from_extension_id(extension_id: &str) -> Option<Self> {
        match extension_id {
            "aeblfdkhhhdcdjpifhhbdiojplfjncoa"
            | "dppgdflldadfcdiamlkebloendnbcbbc"
            | "khgocmkkpikpnmmkgmdnfckapcdkgfaf" => Some(Self::OnePassword),
            "nngceckbapebfimnlniiiahkandclblb" => Some(Self::Bitwarden),
            "ghmbeldphafepmbegfdlkpapadhbakde" => Some(Self::ProtonPass),
            "oboonakemofpalcgghocfoadofidjkkk" => Some(Self::KeePassXcBrowser),
            "fdjamakpfbbddfjaooikfcpapjohcfmg" => Some(Self::Dashlane),
            "fooolghllnmhmmndgjiamiiodkpenpbb" => Some(Self::NordPass),
            _ => None,
        }
    }

    /// Fallback classification from resolved extension name (for custom/dev unpacked builds).
    #[must_use]
    pub fn from_manifest_name(name: &str) -> Option<Self> {
        let lower = name.to_ascii_lowercase();
        if lower.contains("1password") {
            Some(Self::OnePassword)
        } else if lower.contains("bitwarden") {
            Some(Self::Bitwarden)
        } else if lower.contains("proton pass") {
            Some(Self::ProtonPass)
        } else if lower.contains("keepassxc") {
            Some(Self::KeePassXcBrowser)
        } else if lower.contains("dashlane") {
            Some(Self::Dashlane)
        } else if lower.contains("nordpass") {
            Some(Self::NordPass)
        } else {
            None
        }
    }
}

/// Capability and risk classification derived from an extension's manifest (and optional unpacked
/// `"world": "MAIN"` content scripts).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_password_manager: Option<KnownPasswordManager>,
    pub is_mv3: bool,
    pub uses_native_messaging: bool,
    pub has_action_popup: bool,
    pub has_all_urls_host_access: bool,
    pub has_main_world_content_scripts: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub main_world_matches: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub main_world_scripts: Vec<String>,
    pub intercepts_webauthn_credentials: bool,
    pub passkey_capable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_permissions: Vec<String>,
}

/// Analyze an [`ExtensionManifest`] (and optionally its unpacked directory on disk) into an
/// [`ExtensionCapabilities`] model.
#[must_use]
pub fn analyze_capabilities(
    extension_id: &str,
    manifest: &ExtensionManifest,
    unpacked_dir: Option<&Path>,
) -> ExtensionCapabilities {
    let known_password_manager = KnownPasswordManager::from_extension_id(extension_id)
        .or_else(|| KnownPasswordManager::from_manifest_name(&manifest.name));

    let host_permissions = manifest.effective_host_permissions();
    let api_permissions = manifest.api_permissions();
    let has_all_urls_host_access = host_permissions
        .iter()
        .any(|h| h == "<all_urls>" || h == "*://*/*" || h == "https://*/*" || h == "http://*/*");

    let mut has_main_world_content_scripts = false;
    let mut main_world_matches = Vec::new();
    let mut main_world_scripts = Vec::new();

    for cs in &manifest.content_scripts {
        if cs.world == ContentScriptWorld::Main {
            has_main_world_content_scripts = true;
            for m in &cs.matches {
                if !main_world_matches.contains(m) {
                    main_world_matches.push(m.clone());
                }
            }
            for js in &cs.js {
                if !main_world_scripts.contains(js) {
                    main_world_scripts.push(js.clone());
                }
            }
        }
    }

    let script_body_intercepts_webauthn = unpacked_dir.is_some_and(|root| {
        main_world_scripts
            .iter()
            .any(|rel| script_mentions_webauthn(root, rel))
    });

    let manifest_mentions_webauthn = has_main_world_content_scripts
        && (main_world_scripts.iter().any(|s| {
            let lower = s.to_ascii_lowercase();
            lower.contains("webauthn")
                || lower.contains("passkey")
                || lower.contains("fido")
                || lower.contains("credentials")
        }) || manifest.description.as_deref().is_some_and(|d| {
            let lower = d.to_ascii_lowercase();
            lower.contains("passkey") || lower.contains("webauthn")
        }) || manifest.name.to_ascii_lowercase().contains("passkey"));

    let intercepts_webauthn_credentials =
        script_body_intercepts_webauthn || manifest_mentions_webauthn;

    let known_passkey_provider =
        known_password_manager.is_some_and(KnownPasswordManager::supports_extension_passkeys);

    // An extension is classified as passkey-capable if:
    // 1. It is a known passkey-capable password manager (e.g. 1Password, Bitwarden, Proton Pass,
    //    KeePassXC-Browser) — either declaring `"world": "MAIN"` scripts or known by ID, OR
    // 2. It declares `"world": "MAIN"` content scripts that intercept `navigator.credentials` /
    //    mention WebAuthn/passkeys.
    let passkey_capable = known_passkey_provider
        || (has_main_world_content_scripts && intercepts_webauthn_credentials);

    ExtensionCapabilities {
        known_password_manager,
        is_mv3: manifest.is_mv3(),
        uses_native_messaging: manifest.uses_native_messaging(),
        has_action_popup: manifest.effective_popup().is_some(),
        has_all_urls_host_access,
        has_main_world_content_scripts,
        main_world_matches,
        main_world_scripts,
        intercepts_webauthn_credentials,
        passkey_capable,
        api_permissions,
        host_permissions,
    }
}

fn script_mentions_webauthn(unpacked_dir: &Path, script_rel_path: &str) -> bool {
    let rel = Path::new(script_rel_path);
    if rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return false;
    }
    let full = unpacked_dir.join(rel);
    let Ok(meta) = fs::metadata(&full) else {
        return false;
    };
    if !meta.is_file() || meta.len() > MAX_MAIN_WORLD_SCRIPT_SCAN_BYTES {
        return false;
    }
    let Ok(text) = fs::read_to_string(&full) else {
        return false;
    };
    text.contains("navigator.credentials") || text.contains("PublicKeyCredential")
}

/// Summary of one passkey-capable extension participating in a dual-extension conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyProviderSummary {
    pub extension_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_password_manager: Option<KnownPasswordManager>,
    pub has_main_world_content_scripts: bool,
}

/// Conflict report produced when more than one enabled passkey-capable extension is active
/// in the same profile (`BWB-1671`, `docs/auth-extensions.md` §4.1).
///
/// Per Phase 3 empirical verification (`docs/phase-3-auth-extensions.md` §3.2 item 5),
/// Chromium executes `"world": "MAIN"` content scripts in lexicographical Extension ID order.
/// Consequently, the provider with the highest extension ID (`winning_extension_id`) deterministically
/// shadows every earlier provider (`shadowed_extension_ids`), regardless of install order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyConflict {
    pub profile: String,
    /// Conflicting enabled providers sorted in Chromium Main World execution order (ID ascending).
    pub providers: Vec<PasskeyProviderSummary>,
    /// Extension ID that executes last and therefore wins `navigator.credentials`.
    pub winning_extension_id: String,
    /// Extension IDs that execute earlier and are silently shadowed.
    pub shadowed_extension_ids: Vec<String>,
    /// Clear user-facing warning for `About` and `Archive -> Extensions`.
    pub warning_message: String,
}

/// Lightweight input descriptor for [`detect_passkey_conflicts`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasskeyCandidate<'a> {
    pub extension_id: &'a str,
    pub name: &'a str,
    pub enabled: bool,
    pub capabilities: &'a ExtensionCapabilities,
}

/// Detect whether a profile has more than one enabled passkey-capable extension.
///
/// Disabled extensions are ignored. Returns `None` when 0 or 1 passkey extensions are enabled.
#[must_use]
pub fn detect_passkey_conflicts<'a>(
    profile: &str,
    candidates: impl IntoIterator<Item = PasskeyCandidate<'a>>,
) -> Option<PasskeyConflict> {
    let mut providers: Vec<PasskeyProviderSummary> = candidates
        .into_iter()
        .filter(|c| c.enabled && c.capabilities.passkey_capable)
        .map(|c| PasskeyProviderSummary {
            extension_id: c.extension_id.to_owned(),
            name: c.name.to_owned(),
            known_password_manager: c.capabilities.known_password_manager,
            has_main_world_content_scripts: c.capabilities.has_main_world_content_scripts,
        })
        .collect();

    if providers.len() <= 1 {
        return None;
    }

    // Chromium injects `"world": "MAIN"` content scripts in lexicographical Extension ID order.
    providers.sort_by(|a, b| a.extension_id.cmp(&b.extension_id));

    let winning = providers.last()?;
    let winning_extension_id = winning.extension_id.clone();
    let winning_name = winning.name.clone();
    let shadowed_extension_ids: Vec<String> = providers[..providers.len() - 1]
        .iter()
        .map(|p| p.extension_id.clone())
        .collect();
    let names_list: Vec<&str> = providers.iter().map(|p| p.name.as_str()).collect();

    let warning_message = format!(
        "Profile `{profile}` has {} enabled passkey-capable extensions ({}); Chromium executes Main World scripts in Extension ID order so `{winning_name}` ({winning_extension_id}) will shadow earlier providers. Disable all but one in About or Archive -> Extensions.",
        providers.len(),
        names_list.join(", "),
    );

    Some(PasskeyConflict {
        profile: profile.to_owned(),
        providers,
        winning_extension_id,
        shadowed_extension_ids,
        warning_message,
    })
}
