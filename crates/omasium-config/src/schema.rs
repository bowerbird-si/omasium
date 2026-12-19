//! Strongly-typed `OmasiumConfig` covering all locked sections and defaults
//! across `docs/configuration.md`, `docs/right-panel.md`, `docs/reader.md`,
//! `docs/shield.md`, `docs/auth-extensions.md`, `docs/routing-peek.md`,
//! `docs/downloads-media.md`, `docs/memory.md`, `docs/sync.md`,
//! `docs/windows.md`, `docs/organization.md`, and `docs/lenses.md`.

use crate::actions::default_keybindings;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Current supported configuration schema version.
pub const SUPPORTED_CONFIG_VERSION: u32 = 1;

/// Built-in default human profile name.
pub const DEFAULT_PROFILE_NAME: &str = "Main";

/// Root configuration model for Omasium.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OmasiumConfig {
    pub version: u32,
    pub appearance: AppearanceConfig,
    pub rail: RailConfig,
    pub chrome: ChromeConfig,
    pub panel: PanelConfig,
    pub agent: AgentConfig,
    pub notes: NotesConfig,
    pub browsing: BrowsingConfig,
    pub workspaces: Vec<WorkspaceConfig>,
    pub commands: BTreeMap<String, UserCommandConfig>,
    pub keys: BTreeMap<String, String>,
    pub global_keys: BTreeMap<String, GlobalKeyConfig>,
    pub sites: BTreeMap<String, SiteRuleConfig>,
    pub windows: WindowsConfig,
    pub splits: SplitsConfig,
    pub organization: OrganizationConfig,
    pub cleanup: CleanupConfig,
    pub memory: MemoryConfig,
    pub reader: ReaderConfig,
    #[serde(default)]
    pub styler: StylerConfig,
    pub reading_list: ReadingListConfig,
    pub sync: SyncConfig,
    pub shield: ShieldConfig,
    pub extensions: ExtensionsConfig,
    pub vault: VaultConfig,
    pub passkeys: PasskeysConfig,
    pub peek: PeekConfig,
    pub external_links: ExternalLinksConfig,
    pub routing: RoutingConfig,
    pub downloads: DownloadsConfig,
    pub media: MediaConfig,
    pub pip: PipConfig,
    pub history: HistoryConfig,
    pub automation: AutomationConfig,
    pub lenses: LensesConfig,
}

impl Default for OmasiumConfig {
    fn default() -> Self {
        Self {
            version: SUPPORTED_CONFIG_VERSION,
            appearance: AppearanceConfig::default(),
            rail: RailConfig::default(),
            chrome: ChromeConfig::default(),
            panel: PanelConfig::default(),
            agent: AgentConfig::default(),
            notes: NotesConfig::default(),
            browsing: BrowsingConfig::default(),
            workspaces: Vec::new(),
            commands: BTreeMap::new(),
            keys: default_keybindings(),
            global_keys: BTreeMap::new(),
            sites: BTreeMap::new(),
            windows: WindowsConfig::default(),
            splits: SplitsConfig::default(),
            organization: OrganizationConfig::default(),
            cleanup: CleanupConfig::default(),
            memory: MemoryConfig::default(),
            reader: ReaderConfig::default(),
            styler: StylerConfig::default(),
            reading_list: ReadingListConfig::default(),
            sync: SyncConfig::default(),
            shield: ShieldConfig::default(),
            extensions: ExtensionsConfig::default(),
            vault: VaultConfig::default(),
            passkeys: PasskeysConfig::default(),
            peek: PeekConfig::default(),
            external_links: ExternalLinksConfig::default(),
            routing: RoutingConfig::default(),
            downloads: DownloadsConfig::default(),
            media: MediaConfig::default(),
            pip: PipConfig::default(),
            history: HistoryConfig::default(),
            automation: AutomationConfig::default(),
            lenses: LensesConfig::default(),
        }
    }
}

impl OmasiumConfig {
    /// Resolves the effective profile name for a configured workspace, falling
    /// back to `browsing.default_profile` (`Main`) when omitted.
    #[must_use]
    pub fn workspace_profile<'a>(&'a self, workspace_name: &str) -> Option<&'a str> {
        self.workspaces
            .iter()
            .find(|ws| ws.name == workspace_name)
            .map(|ws| {
                ws.profile
                    .as_deref()
                    .unwrap_or(self.browsing.default_profile.as_str())
            })
    }

    /// Returns the full catalog ID (`user.<name>`) for every configured user command.
    #[must_use]
    pub fn user_command_ids(&self) -> Vec<String> {
        self.commands
            .keys()
            .map(|name| format!("user.{name}"))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Appearance & Rail (`docs/configuration.md`, `docs/organization.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RailNumbersMode {
    #[default]
    HoldCtrl,
    Always,
    Never,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabDetailsMode {
    #[default]
    Closed,
    Open,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppearanceRailConfig {
    pub visible: bool,
    pub numbers: RailNumbersMode,
}

impl Default for AppearanceRailConfig {
    fn default() -> Self {
        Self {
            visible: true,
            numbers: RailNumbersMode::HoldCtrl,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppearanceConfig {
    pub theme: String,
    pub rail: AppearanceRailConfig,
    pub tab_details: TabDetailsMode,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            theme: "omarchy".to_owned(),
            rail: AppearanceRailConfig::default(),
            tab_details: TabDetailsMode::Closed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RailConfig {
    pub visible: bool,
    pub numbers: RailNumbersMode,
    pub global_pins_max: usize,
    pub show_cold_dim: bool,
    pub hover_preview: bool,
    pub hover_delay_ms: u64,
    pub nest_opened_tabs: bool,
}

impl Default for RailConfig {
    fn default() -> Self {
        Self {
            visible: true,
            numbers: RailNumbersMode::HoldCtrl,
            global_pins_max: 6,
            show_cold_dim: true,
            hover_preview: true,
            hover_delay_ms: 240,
            nest_opened_tabs: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Chrome, Right Panel, Agent & Notes (`docs/right-panel.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TopbarMode {
    #[default]
    Always,
    Auto,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromeConfig {
    pub topbar: TopbarMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelTab {
    About,
    Note,
    Read,
    Saved,
    Agent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelDockMode {
    #[default]
    Auto,
    Overlay,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelConfig {
    pub tabs: Vec<PanelTab>,
    pub dock: PanelDockMode,
    /// Drawer width in logical pixels (validated `280..=520`, default `300`).
    pub width: u32,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            tabs: vec![
                PanelTab::About,
                PanelTab::Note,
                PanelTab::Read,
                PanelTab::Saved,
                PanelTab::Agent,
            ],
            dock: PanelDockMode::Auto,
            width: 300,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub command: String,
    pub fallback_dir: String,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            command: "omarchy agent --inline".to_owned(),
            fallback_dir: "~/Work".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotesConfig {
    pub dir: String,
}

impl Default for NotesConfig {
    fn default() -> Self {
        Self {
            dir: "~/.local/share/omasium/notes".to_owned(),
        }
    }
}

// ---------------------------------------------------------------------------
// Browsing & Workspaces (`docs/configuration.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowsingConfig {
    pub default_profile: String,
    pub restore_tabs: bool,
    pub search_url: String,
}

impl Default for BrowsingConfig {
    fn default() -> Self {
        Self {
            default_profile: DEFAULT_PROFILE_NAME.to_owned(),
            restore_tabs: true,
            search_url: "https://duckduckgo.com/?q={query}".to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceProjectConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub t3: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dev_machine: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDesktopConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePinConfig {
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConfig {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<WorkspaceProjectConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desktop: Option<WorkspaceDesktopConfig>,
    #[serde(default)]
    pub pins: Vec<WorkspacePinConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<CleanupConfig>,
}

// ---------------------------------------------------------------------------
// Commands & Global Keys (`docs/configuration.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserCommandConfig {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<String, serde_json::Value>,
    /// Workflow path relative to the user's omasium config directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GlobalKeyConfig {
    pub label: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub args: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub override_omarchy: bool,
}

// ---------------------------------------------------------------------------
// Sites (`docs/configuration.md`, `docs/reader.md`, `docs/shield.md`, `docs/memory.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteMemoryPolicy {
    Default,
    FreezeOnly,
    KeepAwake,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteReaderConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto: Option<bool>,
    #[serde(default)]
    pub strip: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteStylerConfig {
    pub auto: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteRuleConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub styler: Option<SiteStylerConfig>,
    #[serde(default)]
    pub passthrough: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shield: Option<ShieldMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<SiteMemoryPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reader: Option<SiteReaderConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

// ---------------------------------------------------------------------------
// Windows & Splits (`docs/windows.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowsConfig {
    pub detached_fold_rail: bool,
    pub cross_window_search: bool,
}

impl Default for WindowsConfig {
    fn default() -> Self {
        Self {
            detached_fold_rail: true,
            cross_window_search: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    #[default]
    Horizontal,
    Vertical,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SplitsConfig {
    pub default_axis: SplitAxis,
    /// Clamped/validated within `0.25..=0.75` (default `0.5`).
    pub default_ratio: f64,
    pub animate: bool,
}

impl Default for SplitsConfig {
    fn default() -> Self {
        Self {
            default_axis: SplitAxis::Horizontal,
            default_ratio: 0.5,
            animate: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Organization & Cleanup (`docs/organization.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupMode {
    #[default]
    Off,
    StashToFolder,
    Archive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupProtection {
    Active,
    Pinned,
    Drafts,
    Audio,
    Downloads,
    Loans,
    Splits,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupConfig {
    pub mode: CleanupMode,
    pub after: String,
    pub after_secs: u64,
    pub protect: Vec<CleanupProtection>,
}

impl Default for CleanupConfig {
    fn default() -> Self {
        Self {
            mode: CleanupMode::Off,
            after: "24h".to_owned(),
            after_secs: 24 * 3600,
            protect: vec![
                CleanupProtection::Active,
                CleanupProtection::Pinned,
                CleanupProtection::Drafts,
                CleanupProtection::Audio,
                CleanupProtection::Downloads,
                CleanupProtection::Loans,
                CleanupProtection::Splits,
            ],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrganizationConfig {
    pub max_folder_depth: u8,
    pub global_pins_max: usize,
    pub cleanup: CleanupConfig,
}

impl Default for OrganizationConfig {
    fn default() -> Self {
        Self {
            max_folder_depth: 2,
            global_pins_max: 6,
            cleanup: CleanupConfig::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Memory (`docs/memory.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectPinnedMode {
    #[default]
    FreezeOnly,
    KeepAwake,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMemoryConfig {
    pub idle_freeze_sec: Option<u64>,
    pub idle_suspend_sec: Option<u64>,
}

impl Default for AgentMemoryConfig {
    fn default() -> Self {
        Self {
            idle_freeze_sec: Some(120),
            idle_suspend_sec: Some(900),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryConfig {
    pub lazy_session_restore: bool,
    pub freeze_after_sec: Option<u64>,
    pub hibernate_after_sec: Option<u64>,
    pub max_live_tabs: usize,
    pub protect_pinned: ProtectPinnedMode,
    pub psi_reclaim: bool,
    pub zram_proactive_reclaim: bool,
    pub agents: AgentMemoryConfig,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            lazy_session_restore: true,
            freeze_after_sec: Some(300),
            hibernate_after_sec: None,
            max_live_tabs: 16,
            protect_pinned: ProtectPinnedMode::FreezeOnly,
            psi_reclaim: true,
            zram_proactive_reclaim: false,
            agents: AgentMemoryConfig::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Reader & Reading List (`docs/reader.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderFontFamily {
    #[default]
    Sans,
    Serif,
    Mono,
}

impl ReaderFontFamily {
    pub const fn next(self) -> Self {
        match self {
            Self::Sans => Self::Serif,
            Self::Serif => Self::Mono,
            Self::Mono => Self::Sans,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Sans => "Sans",
            Self::Serif => "Serif",
            Self::Mono => "Mono",
        }
    }

    pub const fn key(self) -> &'static str {
        match self {
            Self::Sans => "sans",
            Self::Serif => "serif",
            Self::Mono => "mono",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [Self::Sans, Self::Serif, Self::Mono]
            .into_iter()
            .find(|f| f.key() == value)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderDefaultMode {
    #[default]
    Article,
    Full,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReaderCopyFormat {
    #[default]
    SourceHeader,
    Frontmatter,
    Body,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StylerConfig {
    #[serde(default)]
    pub font_family: ReaderFontFamily,
    pub auto_tuned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReaderConfig {
    #[serde(default)]
    pub auto_tuned: bool,
    /// Reading measure (`"56ch"` .. `"84ch"`, default `"68ch"`).
    pub measure: String,
    pub font_size: u32,
    pub font_family: ReaderFontFamily,
    pub default_mode: ReaderDefaultMode,
    pub copy_format: ReaderCopyFormat,
    /// Milliseconds before freezing hidden tab while in Reader Mode (`0` disables).
    pub freeze_tab_after_ms: u64,
    pub strip_tracking_params: bool,
}

impl Default for ReaderConfig {
    fn default() -> Self {
        Self {
            auto_tuned: false,
            measure: "68ch".to_owned(),
            font_size: 16,
            font_family: ReaderFontFamily::Sans,
            default_mode: ReaderDefaultMode::Article,
            copy_format: ReaderCopyFormat::SourceHeader,
            freeze_tab_after_ms: 5000,
            strip_tracking_params: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingListAssetsMode {
    #[default]
    Local,
    Remote,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadingListConfig {
    pub dir: String,
    pub filename: String,
    pub assets: ReadingListAssetsMode,
    pub max_assets_mb: u32,
    pub open_in_reader: bool,
}

impl Default for ReadingListConfig {
    fn default() -> Self {
        Self {
            dir: "~/.local/share/omasium/reading-list".to_owned(),
            filename: "{date}-{slug}.md".to_owned(),
            assets: ReadingListAssetsMode::Local,
            max_assets_mb: 16,
            open_in_reader: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Sync (`docs/sync.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    #[default]
    Off,
    Folder,
    Tailscale,
    Bowerbird,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncAssetsMode {
    #[default]
    Local,
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncOpenTabsMode {
    Off,
    #[default]
    DeviceList,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFolderConfig {
    pub path: String,
    pub encrypt: bool,
}

impl Default for SyncFolderConfig {
    fn default() -> Self {
        Self {
            path: "~/Sync/omasium".to_owned(),
            encrypt: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTailscaleConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_peer: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBowerbirdConfig {
    pub endpoint: String,
}

impl Default for SyncBowerbirdConfig {
    fn default() -> Self {
        Self {
            endpoint: "https://sync.bowerbird.si".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncIncludeConfig {
    pub bookmarks: bool,
    pub pins: bool,
    pub reading_list: bool,
    pub reading_list_assets: SyncAssetsMode,
    pub workspaces: bool,
    pub open_tabs: SyncOpenTabsMode,
    pub extensions: bool,
    pub history: bool,
}

impl Default for SyncIncludeConfig {
    fn default() -> Self {
        Self {
            bookmarks: true,
            pins: true,
            reading_list: true,
            reading_list_assets: SyncAssetsMode::Local,
            workspaces: true,
            open_tabs: SyncOpenTabsMode::DeviceList,
            extensions: true,
            history: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncConfig {
    pub mode: SyncMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    pub folder: SyncFolderConfig,
    pub tailscale: SyncTailscaleConfig,
    pub bowerbird: SyncBowerbirdConfig,
    pub include: SyncIncludeConfig,
}

// ---------------------------------------------------------------------------
// Shield (`docs/shield.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldMode {
    Off,
    #[default]
    Standard,
    Strict,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShieldConfig {
    pub mode: ShieldMode,
    pub cookie_banners: bool,
    pub cname_uncloak: bool,
    pub debounce: bool,
    pub strip_params: bool,
    pub https_upgrade: bool,
    pub sponsorblock: bool,
    pub lists: Vec<String>,
    pub custom_filters: String,
}

impl Default for ShieldConfig {
    fn default() -> Self {
        Self {
            mode: ShieldMode::Standard,
            cookie_banners: true,
            cname_uncloak: true,
            debounce: true,
            strip_params: true,
            https_upgrade: true,
            sponsorblock: false,
            lists: vec![
                "easylist".to_owned(),
                "easyprivacy".to_owned(),
                "ublock-filters".to_owned(),
                "ublock-quick-fixes".to_owned(),
                "brave-unbreak".to_owned(),
                "fanboy-cookie".to_owned(),
            ],
            custom_filters: "~/.config/omasium/shield/custom-filters.txt".to_owned(),
        }
    }
}

// ---------------------------------------------------------------------------
// Extensions, Vault & Passkeys (`docs/auth-extensions.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionsConfig {
    /// Hard cap: `0..=2` slots left of `◨•` (default `2`, 0 pinned by default).
    pub max_topbar_pins: usize,
    pub pinned: Vec<String>,
    pub read_chromium_native_hosts: bool,
    pub allow_in_private: Vec<String>,
}

impl Default for ExtensionsConfig {
    fn default() -> Self {
        Self {
            max_topbar_pins: 2,
            pinned: Vec::new(),
            read_chromium_native_hosts: true,
            allow_in_private: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultBackend {
    #[default]
    Off,
    #[serde(rename = "1password")]
    OnePassword,
    Bitwarden,
    #[serde(rename = "keepassxc")]
    KeePassXc,
    Pass,
    Gopass,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultConfig {
    pub backend: VaultBackend,
    pub trigger: String,
    pub clear_clipboard_secs: u64,
}

impl Default for VaultConfig {
    fn default() -> Self {
        Self {
            backend: VaultBackend::Off,
            trigger: "Ctrl+Shift+\\".to_owned(),
            clear_clipboard_secs: 30,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasskeyHardwareHost {
    #[default]
    ChromePopup,
    GpuiCtap2,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeysConfig {
    pub warn_multiple_extensions: bool,
    pub hardware_host: PasskeyHardwareHost,
}

impl Default for PasskeysConfig {
    fn default() -> Self {
        Self {
            warn_multiple_extensions: true,
            hardware_host: PasskeyHardwareHost::ChromePopup,
        }
    }
}

// ---------------------------------------------------------------------------
// Peek, External Links & Routing (`docs/routing-peek.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeekEscCloses {
    #[default]
    WhenClean,
    Always,
    Never,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeekConfig {
    pub enabled: bool,
    pub size: [u32; 2],
    pub ephemeral_history: bool,
    pub esc_closes: PeekEscCloses,
}

impl Default for PeekConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            size: [960, 680],
            ephemeral_history: true,
            esc_closes: PeekEscCloses::WhenClean,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalLinkFocus {
    #[default]
    Activate,
    Background,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalLinksConfig {
    pub default_target: String,
    pub focus: ExternalLinkFocus,
    pub reuse_existing_tab: bool,
    pub oauth_guard: bool,
}

impl Default for ExternalLinksConfig {
    fn default() -> Self {
        Self {
            default_target: "last_active".to_owned(),
            focus: ExternalLinkFocus::Activate,
            reuse_existing_tab: true,
            oauth_guard: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingAmbiguousPolicy {
    #[default]
    LastActive,
    Ask,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutingInternalPolicy {
    Off,
    #[default]
    Hint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingRuleConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_app: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus: Option<ExternalLinkFocus>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingConfig {
    pub on_ambiguous: RoutingAmbiguousPolicy,
    pub apply_to_internal: RoutingInternalPolicy,
    pub rules: Vec<RoutingRuleConfig>,
}

// ---------------------------------------------------------------------------
// Downloads, Media & Picture-in-Picture (`docs/downloads-media.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadsConfig {
    pub dir: String,
    pub ask_where: bool,
    pub pill_linger_secs: u64,
    pub write_origin_xattr: bool,
}

impl Default for DownloadsConfig {
    fn default() -> Self {
        Self {
            dir: "~/Downloads".to_owned(),
            ask_where: false,
            pill_linger_secs: 15,
            write_origin_xattr: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MprisPrivateMode {
    #[default]
    Hide,
    Generic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoplayPolicy {
    Allow,
    #[default]
    BlockAudible,
    BlockAll,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaConfig {
    pub mpris: bool,
    pub mpris_private: MprisPrivateMode,
    pub autoplay: AutoplayPolicy,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            mpris: true,
            mpris_private: MprisPrivateMode::Hide,
            autoplay: AutoplayPolicy::BlockAudible,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipAutoMode {
    #[default]
    Off,
    Meetings,
    Media,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipCorner {
    #[default]
    TopRight,
    BottomRight,
    TopLeft,
    BottomLeft,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipConfig {
    pub auto: PipAutoMode,
    pub size: [u32; 2],
    pub corner: PipCorner,
    pub pin_across_workspaces: bool,
}

impl Default for PipConfig {
    fn default() -> Self {
        Self {
            auto: PipAutoMode::Off,
            size: [600, 338],
            corner: PipCorner::TopRight,
            pin_across_workspaces: true,
        }
    }
}

// ---------------------------------------------------------------------------
// History, Automation & Lenses (`docs/configuration.md`, `docs/lenses.md`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryExcerptsMode {
    Off,
    #[default]
    OptIn,
    On,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryConfig {
    pub days: u32,
    pub excerpts: HistoryExcerptsMode,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            days: 30,
            excerpts: HistoryExcerptsMode::OptIn,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationDefaultAccess {
    /// Prompt before connecting an external client (default).
    #[default]
    Ask,
    /// Refuse external client connections by default.
    Deny,
}

impl AutomationDefaultAccess {
    /// Returns true if `self` is strictly more restrictive than `other`.
    #[must_use]
    pub const fn is_tighter_than(self, other: Self) -> bool {
        matches!((self, other), (Self::Deny, Self::Ask))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationConfig {
    pub default_access: AutomationDefaultAccess,
    pub timeout_ms: u64,
}

impl Default for AutomationConfig {
    fn default() -> Self {
        Self {
            default_access: AutomationDefaultAccess::Ask,
            timeout_ms: 10_000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LensesConfig {
    pub auto_enable: Vec<String>,
    pub dir: String,
    pub overrides: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
}

impl Default for LensesConfig {
    fn default() -> Self {
        Self {
            auto_enable: Vec::new(),
            dir: "~/.config/omasium/lenses".to_owned(),
            overrides: BTreeMap::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Duration & Measure helpers
// ---------------------------------------------------------------------------

/// Parses a human duration string such as `"30s"`, `"15m"`, `"12h"`, `"7d"` into seconds.
pub fn parse_duration_secs(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err(format!(
            "duration `{raw}` must end with `s`, `m`, `h`, or `d` (for example `24h`)"
        ));
    }
    let (num_str, unit) = trimmed.split_at(trimmed.len() - 1);
    let value: u64 = num_str
        .parse()
        .map_err(|_| format!("invalid numeric duration in `{raw}`"))?;
    if value == 0 {
        return Err(format!("duration `{raw}` must be greater than zero"));
    }
    let mult = match unit {
        "s" => 1u64,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => {
            return Err(format!(
                "unsupported duration unit `{unit}` in `{raw}`; expected `s`, `m`, `h`, or `d`"
            ));
        }
    };
    value
        .checked_mul(mult)
        .ok_or_else(|| format!("duration `{raw}` overflows seconds"))
}

/// Validates a Reader Mode column measure (`"56ch"` .. `"84ch"`).
pub fn validate_reader_measure(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    let Some(num_str) = trimmed.strip_suffix("ch") else {
        return Err(format!(
            "reader.measure `{raw}` must be in `ch` units between 56ch and 84ch"
        ));
    };
    let chars: u32 = num_str
        .parse()
        .map_err(|_| format!("invalid reader.measure `{raw}`"))?;
    if !(56..=84).contains(&chars) {
        return Err(format!(
            "reader.measure `{raw}` out of supported range 56ch..=84ch"
        ));
    }
    Ok(chars)
}
