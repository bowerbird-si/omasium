//! Phase 6 Omarchy Desktop Integration crate (`omasium-omarchy`).
//!
//! Covers:
//! - Live Omarchy Appearance Adapter (`BWB-1534`, `BWB-1535`, `BWB-1536`)
//! - Pure-Rust Hyprland Unix Socket IPC, Monitor Hotplug Tracking & Window Rules (`BWB-1540`, `BWB-1678`)
//! - Opt-in Launcher Tab Index (`BWB-1541`)
//! - Validated Which Key / Omarchy Global Shortcut Export (`BWB-1542`)
//! - Typed Bar Chip State Machine & Notifications Contract (`BWB-1543`)
//! - Native Linux MPRIS2 Service `org.mpris.MediaPlayer2.omasium` (`BWB-1688`)
//!
//! Pure Rust with zero graphics/GPUI/CEF dependencies; degrades gracefully whenever
//! Omarchy, Hyprland, or session D-Bus services are unavailable.

pub mod appearance;
pub mod error;
pub mod hyprland;
pub mod launcher;
pub mod mpris;
pub mod shortcuts;
pub mod status;

pub use appearance::{
    AppearanceAdapter, AppearancePaths, AppearanceReloadResult, AppearanceWatchHandle, BorderWidth,
    BuiltinTheme, ControlStateStyle, ControlsTokens, FontResolver, FontconfigResolver,
    HyprlandAppearance, HyprlandBorderTokens, OmarchyTheme, PaletteColors, Rgb, Rgba,
    RoundingProvider, SecurityCue, SecurityLevel, SemanticPalette, SpacingTokens,
    StaticFontResolver, StaticRoundingProvider, StructuralCue, SupervisionCue, SupervisionRole,
    SurfaceTokens, ThemeMode, ThemeSource, TypographyTokens, apply_shell_toml,
    is_relevant_theme_path, load_theme_from_disk,
};
pub use error::OmarchyError;
pub use hyprland::{
    DesktopTopologyTracker, FocusOutcome, HyprlandActiveWindow, HyprlandClient,
    HyprlandClientEntry, HyprlandEvent, HyprlandMonitor, HyprlandSocketPaths, HyprlandTransport,
    HyprlandWorkspace, HyprlandWorkspaceRef, MockHyprlandTransport, OMASIUM_APP_ID,
    OMASIUM_PEEK_APP_ID, OMASIUM_PIP_APP_ID, OmasiumHyprlandRules, PASSKEYS_DIALOG_TITLE_REGEX,
    TopologyEffect, TrackedWindowBinding, UnixHyprlandTransport, WindowFocusTarget,
    parse_hyprland_event_line,
};
pub use launcher::{
    LAUNCHER_INDEX_VERSION, LauncherIndexBuilder, LauncherIndexConfig, LauncherIndexEntry,
    LauncherIndexSnapshot, LauncherTabInput, clean_safe_origin, clean_tab_title,
    stable_tab_focus_id,
};
pub use mpris::{
    MPRIS_BUS_NAME, MPRIS_DESKTOP_ENTRY, MPRIS_IDENTITY, MPRIS_OBJECT_PATH, MediaPlaybackStatus,
    MediaTabState, MprisCommand, MprisController, MprisDbusService, MprisMetadata,
    MprisPlayerInterface, MprisRootInterface, MprisSnapshot, PRIVATE_PLAYBACK_TITLE,
    PRIVATE_TRACK_OBJECT_PATH,
};
pub use shortcuts::{
    GlobalKeyBinding, MAX_WHICH_KEY_LABEL_LEN, SkippedShortcut, WHICH_KEY_EXPORT_VERSION,
    WhichKeyEntry, WhichKeyExport, default_omarchy_global_shortcuts, export_which_key_from_config,
    export_which_key_from_effective, export_which_key_shortcuts, format_omarchy_hyprland_chord,
    is_reserved_super_digit, validate_global_binding,
};
pub use status::{
    BAR_CONTRACT_VERSION, BarChipCounts, BarChipSegment, BarChipSnapshot, BarChipState,
    BarChipStateMachine, BarFlyoutItem, BarProtocolMessage, DesktopNotification,
    NotificationCenter, NotificationKind, NotificationUrgency, NotificationView,
    SessionActivityState, SupervisedSessionEntry, WaitingReason,
};
