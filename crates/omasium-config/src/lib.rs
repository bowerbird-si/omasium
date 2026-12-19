//! Sandboxed Lua 5.4 configuration host for Omasium (`BWB-1487`, `BWB-1488`, `BWB-1489`).
//!
//! - Evaluates `$XDG_CONFIG_HOME/omasium/config.lua` inside a strict Lua 5.4 sandbox
//!   (`os`, `io`, `package`, `debug`, `dofile`, `loadfile`, `load` stripped; memory and
//!   instruction budgets enforced; `require` confined strictly to user config dir).
//! - Validates the complete strongly-typed [`OmasiumConfig`] schema covering every locked
//!   section across Omasium's specifications before atomically applying updates.
//! - Retains the last-good active configuration on reload failure and tracks per-field
//!   value provenance (`Default` < `UiOverride` < `LuaFile`).

pub mod actions;
pub mod defaults_template;
pub mod diagnostics;
pub mod manager;
pub mod parser;
pub mod sandbox;
pub mod schema;

pub use actions::{
    BUILTIN_ACTIONS, EffectiveKeymap, ExportedGlobalKey, KeybindingEntry, NormalizedChord,
    OMARCHY_PROTECTED_GLOBAL_CHORDS, default_keybindings, is_builtin_action,
    is_protected_omarchy_chord, is_valid_action, parse_chord,
};
pub use defaults_template::default_config_template;
pub use diagnostics::{
    ConfigDiagnostic, ConfigError, DiagnosticKind, DiagnosticSeverity, ExplainedValue, ValueSource,
};
pub use manager::{
    AccessPolicyChange, CheckResult, ConfigManager, EffectiveConfig, LoadOutcome, ReloadDiff,
    ReloadOutcome, UiOverrideStatus, WorkspaceProfileChange,
};
pub use sandbox::{
    EvalOutput, LuaTable, LuaVal, SandboxContext, SandboxLimits, evaluate_lua_config,
};
pub use schema::{
    AgentConfig, AgentMemoryConfig, AppearanceConfig, AppearanceRailConfig, AutomationConfig,
    AutomationDefaultAccess, AutoplayPolicy, BrowsingConfig, ChromeConfig, CleanupConfig,
    CleanupMode, CleanupProtection, DEFAULT_PROFILE_NAME, DownloadsConfig, ExtensionsConfig,
    ExternalLinkFocus, ExternalLinksConfig, GlobalKeyConfig, HistoryConfig, HistoryExcerptsMode,
    LensesConfig, MediaConfig, MemoryConfig, MprisPrivateMode, NotesConfig, OmasiumConfig,
    OrganizationConfig, PanelConfig, PanelDockMode, PanelTab, PasskeyHardwareHost, PasskeysConfig,
    PeekConfig, PeekEscCloses, PipAutoMode, PipConfig, PipCorner, ProtectPinnedMode, RailConfig,
    RailNumbersMode, ReaderConfig, ReaderCopyFormat, ReaderDefaultMode, ReaderFontFamily,
    ReadingListAssetsMode, ReadingListConfig, RoutingAmbiguousPolicy, RoutingConfig,
    RoutingInternalPolicy, RoutingRuleConfig, SUPPORTED_CONFIG_VERSION, ShieldConfig, ShieldMode,
    SiteMemoryPolicy, SiteReaderConfig, SiteRuleConfig, SiteStylerConfig, SplitAxis, SplitsConfig,
    StylerConfig, SyncAssetsMode, SyncBowerbirdConfig, SyncConfig, SyncFolderConfig,
    SyncIncludeConfig, SyncMode, SyncOpenTabsMode, SyncTailscaleConfig, TabDetailsMode, TopbarMode,
    UserCommandConfig, VaultBackend, VaultConfig, WindowsConfig, WorkspaceConfig,
    WorkspaceDesktopConfig, WorkspacePinConfig, WorkspaceProjectConfig, parse_duration_secs,
    validate_reader_measure,
};
