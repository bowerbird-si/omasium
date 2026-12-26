//! Native GPUI Settings & Control Centre (`Ctrl+,` / `omasium://settings`).
//!
//! Renders as a full-viewport native GPUI view inside the main content area (zero
//! modal box, zero scrim; 30 px top bar and left rail stay intact) backed live by
//! `omasium_config::ConfigManager`:
//! - Changes persist cleanly to `$XDG_CONFIG_HOME/omasium/ui-preferences.toml` and
//!   apply immediately without touching hand-written `config.lua`.
//! - Every row surfaces explicit provenance (`Default` · `UI` · `Lua`). Any setting
//!   explicitly controlled by `config.lua` displays a `Lua` badge and directs edits
//!   to `config.lua` (with 1-click **Open config.lua** & **Reload config.lua**).

use std::collections::BTreeMap;

use gpui::{
    AnyElement, Context, FontWeight, Role, ScrollHandle, SharedString, div, prelude::*, px, rgb,
};
use omasium_config::{
    AutomationDefaultAccess, AutoplayPolicy, OmasiumConfig, PanelDockMode, RailNumbersMode,
    ReaderCopyFormat, ReaderDefaultMode, ShieldMode, SyncMode, TopbarMode, ValueSource,
    VaultBackend,
};

use crate::{Shell, Theme};

use super::icons::{Icon, icon_svg};
use super::layout::WorkspaceSwitcherPlacement;

/// Category sections displayed in the Control Centre left sidebar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsSection {
    #[default]
    General,
    Appearance,
    Reader,
    Privacy,
    System,
    LuaConfig,
}

impl SettingsSection {
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Appearance,
        Self::Reader,
        Self::Privacy,
        Self::System,
        Self::LuaConfig,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Reader => "Reader",
            Self::Privacy => "Privacy & Shield",
            Self::System => "Memory & Sync",
            Self::LuaConfig => "Lua Config",
        }
    }

    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::General => {
                "Startup session, default search engine, history retention, and downloads"
            }
            Self::Appearance => {
                "Tab rail, top bar, workspace switcher placement, and right panel layout"
            }
            Self::Reader => {
                "Automatic Reader and Styler, typography, article scope, and Markdown copy"
            }
            Self::Privacy => {
                "Shield blocking level, zero-storage password vault passthrough, and media"
            }
            Self::System => {
                "Linux RAM pressure engine, local-first CRDT sync, and external agent defaults"
            }
            Self::LuaConfig => "Live provenance between defaults, UI preferences, and config.lua",
        }
    }

    #[must_use]
    pub const fn icon(self) -> Icon {
        match self {
            Self::General => Icon::Compass,
            Self::Appearance => Icon::RailLeft,
            Self::Reader => Icon::Reader,
            Self::Privacy => Icon::Lock,
            Self::System => Icon::Spark,
            Self::LuaConfig => Icon::Code,
        }
    }

    #[must_use]
    pub const fn step(self, reverse: bool) -> Self {
        let idx = match self {
            Self::General => 0,
            Self::Appearance => 1,
            Self::Reader => 2,
            Self::Privacy => 3,
            Self::System => 4,
            Self::LuaConfig => 5,
        };
        let next = if reverse {
            (idx + Self::ALL.len() - 1) % Self::ALL.len()
        } else {
            (idx + 1) % Self::ALL.len()
        };
        Self::ALL[next]
    }
}

/// Curated search engine presets offered in `General → Search`.
pub const SEARCH_ENGINE_PRESETS: &[(&str, &str)] = &[
    ("DuckDuckGo", "https://duckduckgo.com/?q={query}"),
    ("Kagi", "https://kagi.com/search?q={query}"),
    ("Google", "https://www.google.com/search?q={query}"),
    ("Brave", "https://search.brave.com/search?q={query}"),
    ("Startpage", "https://www.startpage.com/do/search?q={query}"),
];

/// Pure data snapshot rendered by the Control Centre.
#[derive(Clone, Debug)]
pub struct SettingsSnapshot {
    pub config: OmasiumConfig,
    pub provenance: BTreeMap<String, ValueSource>,
    pub ui_overrides: BTreeMap<String, serde_json::Value>,
    pub config_lua_path: String,
    pub config_lua_loaded: bool,
    pub ui_prefs_path: String,
    pub workspace_switcher_placement: WorkspaceSwitcherPlacement,
    pub ram_preset_label: String,
    pub ram_pressure_summary: String,
    pub sync_summary: String,
}

impl SettingsSnapshot {
    #[must_use]
    pub fn source_of(&self, field: &str) -> &ValueSource {
        static DEFAULT_SOURCE: ValueSource = ValueSource::Default;
        self.provenance.get(field).unwrap_or(&DEFAULT_SOURCE)
    }
}

/// Render the full-viewport Omarchy-themed Settings & Control Centre.
pub fn render_settings_page(
    section: SettingsSection,
    snap: &SettingsSnapshot,
    scroll: &ScrollHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> impl IntoElement + use<> {
    let hover_bg = theme.hover_fill();

    let sidebar = div()
        .id("settings-sidebar")
        .flex_none()
        .w(px(214.))
        .h_full()
        .bg(rgb(theme.field))
        .border_r_1()
        .border_color(rgb(theme.hairline))
        .px(px(10.))
        .py(px(16.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .px(px(10.))
                .pb(px(10.))
                .flex()
                .items_center()
                .gap(px(8.))
                .child(icon_svg(Icon::Settings, 15., theme.accent))
                .child(
                    div()
                        .text_size(px(theme.text_title()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child("Control Centre"),
                ),
        )
        .children(SettingsSection::ALL.into_iter().map(|sec| {
            let active = sec == section;
            let active_bg = theme.selection;
            let active_fg = theme.foreground;
            let inactive_fg = theme.muted;
            div()
                .id(("settings-nav", sec as usize))
                .role(Role::Tab)
                .cursor_pointer()
                .h(px(32.))
                .px(px(10.))
                .rounded(px(6.))
                .bg(if active {
                    rgb(active_bg)
                } else {
                    rgb(theme.field)
                })
                .border_l_2()
                .border_color(if active {
                    rgb(theme.accent)
                } else {
                    rgb(theme.field)
                })
                .hover(move |s| {
                    if active {
                        s
                    } else {
                        s.bg(rgb(hover_bg)).text_color(rgb(active_fg))
                    }
                })
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(px(theme.text_ui()))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(rgb(if active { active_fg } else { inactive_fg }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_settings_section(sec, cx);
                }))
                .child(icon_svg(
                    sec.icon(),
                    14.,
                    if active { theme.accent } else { theme.muted },
                ))
                .child(sec.label())
        }))
        .child(div().flex_1())
        .child(
            div()
                .pt(px(10.))
                .border_t_1()
                .border_color(rgb(theme.hairline))
                .px(px(8.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(11.)).text_color(rgb(theme.muted)).child(
                    if snap.config_lua_loaded {
                        "Source: config.lua + UI prefs"
                    } else if !snap.ui_overrides.is_empty() {
                        "Source: UI preferences"
                    } else {
                        "Source: Built-in defaults"
                    },
                ))
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(theme.muted))
                        .child(format!(
                            "{} UI override{}",
                            snap.ui_overrides.len(),
                            if snap.ui_overrides.len() == 1 {
                                ""
                            } else {
                                "s"
                            }
                        )),
                ),
        );

    let body_cards: Vec<AnyElement> = match section {
        SettingsSection::General => render_general_section(snap, theme, cx),
        SettingsSection::Appearance => render_appearance_section(snap, theme, cx),
        SettingsSection::Reader => render_reader_section(snap, theme, cx),
        SettingsSection::Privacy => render_privacy_section(snap, theme, cx),
        SettingsSection::System => render_system_section(snap, theme, cx),
        SettingsSection::LuaConfig => render_lua_section(snap, theme, cx),
    };

    let content = div()
        .id("settings-scroll-pane")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(rgb(theme.background))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .px(px(32.))
        .py(px(24.))
        .child(
            div()
                .w_full()
                .max_w(px(760.))
                .mx_auto()
                .flex()
                .flex_col()
                .gap(px(16.))
                .child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(12.))
                        .pb(px(6.))
                        .border_b_1()
                        .border_color(rgb(theme.hairline))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_size(px(theme.text_title() + 4.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(theme.foreground))
                                        .child(section.label()),
                                )
                                .child(
                                    div()
                                        .text_size(px(theme.text_meta()))
                                        .text_color(rgb(theme.muted))
                                        .child(section.subtitle()),
                                ),
                        )
                        .child(
                            div()
                                .id("settings-close-btn")
                                .flex_shrink_0()
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(10.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.hairline))
                                .bg(rgb(theme.field))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.foreground))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dismiss_overlay(None, window, cx);
                                }))
                                .child("Done (Esc)"),
                        ),
                )
                .children(body_cards),
        );

    div()
        .id("settings-page")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .flex()
        .flex_row()
        .bg(rgb(theme.background))
        .child(sidebar)
        .child(content)
}

fn render_general_section(
    snap: &SettingsSnapshot,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Vec<AnyElement> {
    let cfg = &snap.config;
    let current_search = cfg.browsing.search_url.as_str();
    let active_search_label = SEARCH_ENGINE_PRESETS
        .iter()
        .find(|(_, tpl)| *tpl == current_search)
        .map_or("Custom", |(name, _)| *name);

    vec![
        setting_card(
            "Startup & Search",
            "Control session restore and default web search from the Command Palette.",
            theme,
            vec![
                setting_row(
                    "Restore previous session tabs",
                    "Reopen your last workspaces and tabs automatically on startup.",
                    snap.source_of("browsing.restore_tabs"),
                    toggle_pill(
                        "set-restore-tabs",
                        cfg.browsing.restore_tabs,
                        "browsing.restore_tabs",
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Search engine",
                    &format!("Active: {active_search_label} ({current_search})"),
                    snap.source_of("browsing.search_url"),
                    segmented_str_control(
                        "set-search",
                        "browsing.search_url",
                        current_search,
                        &[
                            ("https://duckduckgo.com/?q={query}", "DuckDuckGo"),
                            ("https://kagi.com/search?q={query}", "Kagi"),
                            ("https://www.google.com/search?q={query}", "Google"),
                            ("https://search.brave.com/search?q={query}", "Brave"),
                            ("https://www.startpage.com/do/search?q={query}", "Startpage"),
                        ],
                        theme,
                        cx,
                    ),
                    theme,
                ),
            ],
        ),
        setting_card(
            "History & Downloads",
            "Local SQLite history retention and download file handling.",
            theme,
            vec![
                setting_row(
                    "History retention",
                    "Visited pages older than this window are pruned automatically (0 = keep forever).",
                    snap.source_of("history.days"),
                    segmented_u64_control(
                        "set-history-days",
                        "history.days",
                        u64::from(cfg.history.days),
                        &[
                            (7, "7d"),
                            (30, "30d"),
                            (90, "90d"),
                            (365, "1y"),
                            (0, "Forever"),
                        ],
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Ask where to save downloads",
                    &format!("Current folder: {}", cfg.downloads.dir),
                    snap.source_of("downloads.ask_where"),
                    toggle_pill(
                        "set-dl-ask",
                        cfg.downloads.ask_where,
                        "downloads.ask_where",
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Write download origin xattr",
                    "Attach user.xdg.origin.url extended attribute to downloaded files.",
                    snap.source_of("downloads.write_origin_xattr"),
                    toggle_pill(
                        "set-dl-xattr",
                        cfg.downloads.write_origin_xattr,
                        "downloads.write_origin_xattr",
                        theme,
                        cx,
                    ),
                    theme,
                ),
            ],
        ),
    ]
}

fn render_appearance_section(
    snap: &SettingsSnapshot,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Vec<AnyElement> {
    let cfg = &snap.config;
    let rail_num_str = match cfg.rail.numbers {
        RailNumbersMode::HoldCtrl => "hold_ctrl",
        RailNumbersMode::Always => "always",
        RailNumbersMode::Never => "never",
    };
    let topbar_str = match cfg.chrome.topbar {
        TopbarMode::Always => "always",
        TopbarMode::Auto => "auto",
    };
    let dock_str = match cfg.panel.dock {
        PanelDockMode::Auto => "auto",
        PanelDockMode::Overlay => "overlay",
    };
    let ws_place = snap.workspace_switcher_placement;

    vec![
        setting_card(
            "Left Tab Rail & Top Bar",
            "Colors, typography, and spacing always follow your live Omarchy desktop theme.",
            theme,
            vec![
                setting_row(
                    "Show left tab rail by default",
                    "Toggle anytime with Ctrl+Shift+B.",
                    snap.source_of("rail.visible"),
                    toggle_pill("set-rail-vis", cfg.rail.visible, "rail.visible", theme, cx),
                    theme,
                ),
                setting_row(
                    "Tab shortcut numbers (Ctrl+1–9)",
                    "Show numeric indices on rail rows while holding Ctrl, always, or never.",
                    snap.source_of("rail.numbers"),
                    segmented_str_control(
                        "set-rail-nums",
                        "rail.numbers",
                        rail_num_str,
                        &[
                            ("hold_ctrl", "Hold Ctrl"),
                            ("always", "Always"),
                            ("never", "Never"),
                        ],
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Dim frozen / hibernated tabs",
                    "Subtle visual distinction for background tabs reclaimed by the RAM engine.",
                    snap.source_of("rail.show_cold_dim"),
                    toggle_pill(
                        "set-cold-dim",
                        cfg.rail.show_cold_dim,
                        "rail.show_cold_dim",
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Top bar visibility",
                    "Keep the 30 px chrome bar pinned or auto-hide when browsing.",
                    snap.source_of("chrome.topbar"),
                    segmented_str_control(
                        "set-topbar-mode",
                        "chrome.topbar",
                        topbar_str,
                        &[("always", "Always"), ("auto", "Auto-hide")],
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Workspace switcher placement",
                    "Place the workspace switcher inside the left rail or top bar.",
                    &ValueSource::Default,
                    render_workspace_placement_toggle(ws_place, theme, cx),
                    theme,
                ),
            ],
        ),
        setting_card(
            "Right Panel",
            "Docking behavior and drawer width for About, Note, Read, Saved, History, Downloads & Agent.",
            theme,
            vec![
                setting_row(
                    "Panel dock mode",
                    "Auto docks side-by-side on wide displays and overlays on narrow windows.",
                    snap.source_of("panel.dock"),
                    segmented_str_control(
                        "set-panel-dock",
                        "panel.dock",
                        dock_str,
                        &[("auto", "Auto"), ("overlay", "Overlay")],
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Panel drawer width",
                    "Logical pixel width when docked (also resizable by dragging the edge).",
                    snap.source_of("panel.width"),
                    segmented_u64_control(
                        "set-panel-width",
                        "panel.width",
                        u64::from(cfg.panel.width),
                        &[
                            (280, "280 px"),
                            (300, "300 px"),
                            (340, "340 px"),
                            (400, "400 px"),
                        ],
                        theme,
                        cx,
                    ),
                    theme,
                ),
            ],
        ),
    ]
}

fn render_reader_section(
    snap: &SettingsSnapshot,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Vec<AnyElement> {
    let r = &snap.config.reader;
    let mode_str = match r.default_mode {
        ReaderDefaultMode::Article => "article",
        ReaderDefaultMode::Full => "full",
    };
    let fonts = &[("sans", "Sans"), ("serif", "Serif"), ("mono", "Mono")];
    let copy_str = match r.copy_format {
        ReaderCopyFormat::SourceHeader => "source_header",
        ReaderCopyFormat::Frontmatter => "frontmatter",
        ReaderCopyFormat::Body => "body",
    };

    vec![setting_card(
        "Reader and Styler",
        "Reader shows native prose. Styler changes live website colors. Set site defaults in the About panel.",
        theme,
        vec![
            setting_row(
                "Automatic Reader",
                "Open readable articles and Hacker News discussions on supported sites. Off keeps Reader manual.",
                snap.source_of("reader.auto_tuned"),
                toggle_pill("auto-reader", r.auto_tuned, "reader.auto_tuned", theme, cx),
                theme,
            ),
            setting_row(
                "Automatic Styler",
                "Theme supported news sites, Wikipedia and Hacker News. Off keeps Styler manual.",
                snap.source_of("styler.auto_tuned"),
                toggle_pill(
                    "auto-styler",
                    snap.config.styler.auto_tuned,
                    "styler.auto_tuned",
                    theme,
                    cx,
                ),
                theme,
            ),
            setting_row(
                "Default extraction scope",
                "Article strips nav/infobox clutter; Full keeps tables and reference sections.",
                snap.source_of("reader.default_mode"),
                segmented_str_control(
                    "set-reader-mode",
                    "reader.default_mode",
                    mode_str,
                    &[("article", "Article"), ("full", "Full")],
                    theme,
                    cx,
                ),
                theme,
            ),
            setting_row(
                "Styler typeface",
                "Default for themed websites. Code stays monospace.",
                snap.source_of("styler.font_family"),
                segmented_str_control(
                    "set-styler-font",
                    "styler.font_family",
                    snap.config.styler.font_family.key(),
                    fonts,
                    theme,
                    cx,
                ),
                theme,
            ),
            setting_row(
                "Reader typeface",
                "Default for articles and saved reading.",
                snap.source_of("reader.font_family"),
                segmented_str_control(
                    "set-reader-font",
                    "reader.font_family",
                    r.font_family.key(),
                    fonts,
                    theme,
                    cx,
                ),
                theme,
            ),
            setting_row(
                "Body font size",
                "Base prose size in pixels (also adjustable live with [ and ]).",
                snap.source_of("reader.font_size"),
                render_font_size_stepper(r.font_size, theme, cx),
                theme,
            ),
            setting_row(
                "Column measure",
                "Maximum reading line width in character columns.",
                snap.source_of("reader.measure"),
                segmented_str_control(
                    "set-reader-measure",
                    "reader.measure",
                    &r.measure,
                    &[
                        ("58ch", "58ch"),
                        ("68ch", "68ch"),
                        ("74ch", "74ch"),
                        ("80ch", "80ch"),
                    ],
                    theme,
                    cx,
                ),
                theme,
            ),
            setting_row(
                "Copy Markdown format (Ctrl+Shift+M)",
                "Header format prepended when copying clean Markdown to the clipboard.",
                snap.source_of("reader.copy_format"),
                segmented_str_control(
                    "set-reader-copy",
                    "reader.copy_format",
                    copy_str,
                    &[
                        ("source_header", "Source header"),
                        ("frontmatter", "Frontmatter"),
                        ("body", "Body only"),
                    ],
                    theme,
                    cx,
                ),
                theme,
            ),
        ],
    )]
}

fn render_privacy_section(
    snap: &SettingsSnapshot,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Vec<AnyElement> {
    let cfg = &snap.config;
    let shield_str = match cfg.shield.mode {
        ShieldMode::Off => "off",
        ShieldMode::Standard => "standard",
        ShieldMode::Strict => "strict",
    };
    let vault_str = match cfg.vault.backend {
        VaultBackend::Off => "off",
        VaultBackend::OnePassword => "1password",
        VaultBackend::Bitwarden => "bitwarden",
        VaultBackend::KeePassXc => "keepassxc",
        VaultBackend::Pass => "pass",
        VaultBackend::Gopass => "gopass",
    };
    let autoplay_str = match cfg.media.autoplay {
        AutoplayPolicy::Allow => "allow",
        AutoplayPolicy::BlockAudible => "block_audible",
        AutoplayPolicy::BlockAll => "block_all",
    };

    vec![
        setting_card(
            "Shield & Tracking Protection",
            "Built-in adblock-rust engine running inside the isolated CEF helper.",
            theme,
            vec![setting_row(
                "Default Shield level",
                "Standard blocks ads & trackers; Strict adds aggressive third-party rules.",
                snap.source_of("shield.mode"),
                segmented_str_control(
                    "set-shield-mode",
                    "shield.mode",
                    shield_str,
                    &[
                        ("off", "Off"),
                        ("standard", "Standard"),
                        ("strict", "Strict"),
                    ],
                    theme,
                    cx,
                ),
                theme,
            )],
        ),
        setting_card(
            "Zero-Storage Password Vault & Media",
            "Omasium stores zero passwords; Ctrl+Shift+\\ queries your external vault directly.",
            theme,
            vec![
                setting_row(
                    "Password vault backend",
                    "External password manager invoked by the native Vault picker.",
                    snap.source_of("vault.backend"),
                    segmented_str_control(
                        "set-vault-backend",
                        "vault.backend",
                        vault_str,
                        &[
                            ("off", "Off"),
                            ("1password", "1Password"),
                            ("bitwarden", "Bitwarden"),
                            ("keepassxc", "KeePassXC"),
                            ("pass", "pass"),
                        ],
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Media autoplay policy",
                    "Block unexpected audible media playback across background and new tabs.",
                    snap.source_of("media.autoplay"),
                    segmented_str_control(
                        "set-autoplay",
                        "media.autoplay",
                        autoplay_str,
                        &[
                            ("allow", "Allow"),
                            ("block_audible", "Block audible"),
                            ("block_all", "Block all"),
                        ],
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Desktop MPRIS2 media controls",
                    "Expose live playback metadata and play/pause to Omarchy / Hyprland media keys.",
                    snap.source_of("media.mpris"),
                    toggle_pill("set-mpris", cfg.media.mpris, "media.mpris", theme, cx),
                    theme,
                ),
            ],
        ),
    ]
}

fn render_system_section(
    snap: &SettingsSnapshot,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Vec<AnyElement> {
    let cfg = &snap.config;
    let hover_bg = theme.hover_fill();
    let sync_str = match cfg.sync.mode {
        SyncMode::Off => "off",
        SyncMode::Folder => "folder",
        SyncMode::Tailscale => "tailscale",
        SyncMode::Bowerbird => "bowerbird",
    };
    let auto_str = match cfg.automation.default_access {
        AutomationDefaultAccess::Ask => "ask",
        AutomationDefaultAccess::Deny => "deny",
    };

    vec![
        setting_card(
            "Linux RAM & Pressure Engine",
            &format!(
                "Active preset: {} · {}",
                snap.ram_preset_label, snap.ram_pressure_summary
            ),
            theme,
            vec![
                setting_row(
                    "Memory profile preset",
                    "Apply tuned freeze/hibernate thresholds for 8 GiB, 16 GiB, or 32 GiB+ hosts.",
                    &ValueSource::Default,
                    render_ram_preset_buttons(&snap.ram_preset_label, theme, cx),
                    theme,
                ),
                setting_row(
                    "Max live unfrozen tabs",
                    "Background tabs beyond this cap are eligible for T2 → T3 freezing.",
                    snap.source_of("memory.max_live_tabs"),
                    segmented_u64_control(
                        "set-max-live-tabs",
                        "memory.max_live_tabs",
                        cfg.memory.max_live_tabs as u64,
                        &[(6, "6"), (10, "10"), (16, "16"), (24, "24")],
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Lazy session restore",
                    "Restore background tabs unloaded until selected for instant cold startup.",
                    snap.source_of("memory.lazy_session_restore"),
                    toggle_pill(
                        "set-lazy-restore",
                        cfg.memory.lazy_session_restore,
                        "memory.lazy_session_restore",
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Linux PSI & zram proactive reclaim",
                    "Watch /proc/pressure/memory and zram stats to reclaim memory before OOM.",
                    snap.source_of("memory.psi_reclaim"),
                    toggle_pill(
                        "set-psi-reclaim",
                        cfg.memory.psi_reclaim,
                        "memory.psi_reclaim",
                        theme,
                        cx,
                    ),
                    theme,
                ),
            ],
        ),
        setting_card(
            "Local-First CRDT Sync & External Automation",
            &snap.sync_summary,
            theme,
            vec![
                setting_row(
                    "Sync transport mode",
                    "Mode 1 syncs bookmarks, pins, workspaces, reading list & notes via a local synced folder.",
                    snap.source_of("sync.mode"),
                    segmented_str_control(
                        "set-sync-mode",
                        "sync.mode",
                        sync_str,
                        &[("off", "Off"), ("folder", "Local Folder")],
                        theme,
                        cx,
                    ),
                    theme,
                ),
                setting_row(
                    "Run CRDT sync now",
                    "Merge local changes and peer op-log bundles immediately.",
                    &ValueSource::Default,
                    div()
                        .id("settings-sync-now")
                        .role(Role::Button)
                        .cursor_pointer()
                        .h(px(26.))
                        .px(px(10.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .bg(rgb(theme.selection))
                        .hover(move |s| s.bg(rgb(hover_bg)))
                        .flex()
                        .items_center()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(theme.foreground))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.sync_now_live(window, cx);
                        }))
                        .child("Sync now")
                        .into_any_element(),
                    theme,
                ),
                setting_row(
                    "External CLI / MCP default access",
                    "Require explicit human consent or refuse unapproved external agent requests.",
                    snap.source_of("automation.default_access"),
                    segmented_str_control(
                        "set-auto-access",
                        "automation.default_access",
                        auto_str,
                        &[("ask", "Ask human"), ("deny", "Deny")],
                        theme,
                        cx,
                    ),
                    theme,
                ),
            ],
        ),
    ]
}

fn render_lua_section(
    snap: &SettingsSnapshot,
    theme: &Theme,
    cx: &Context<Shell>,
) -> Vec<AnyElement> {
    let hover_bg = theme.hover_fill();
    let mut cards = vec![setting_card(
        "Lua Configuration & Precedence",
        "Precedence: Built-in defaults < UI Control Centre (ui-preferences.toml) < config.lua. Hand-written Lua always wins.",
        theme,
        vec![
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .font_family(theme.font_mono.clone())
                        .text_color(rgb(theme.foreground))
                        .child(format!("Lua file: {}", snap.config_lua_path)),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .font_family(theme.font_mono.clone())
                        .text_color(rgb(theme.muted))
                        .child(format!("UI prefs: {}", snap.ui_prefs_path)),
                )
                .child(
                    div()
                        .pt(px(8.))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("settings-open-lua")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(12.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.accent))
                                .bg(rgb(theme.selection))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(theme.text_meta()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_config_lua_in_editor(window, cx);
                                }))
                                .child(icon_svg(Icon::ExternalLink, 13., theme.accent))
                                .child("Open config.lua"),
                        )
                        .child(
                            div()
                                .id("settings-reload-lua")
                                .role(Role::Button)
                                .cursor_pointer()
                                .h(px(28.))
                                .px(px(12.))
                                .rounded(px(6.))
                                .border_1()
                                .border_color(rgb(theme.border))
                                .bg(rgb(theme.background))
                                .hover(move |s| s.bg(rgb(hover_bg)))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.foreground))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reload_lua_config(window, cx);
                                }))
                                .child(icon_svg(Icon::Reload, 13., theme.muted))
                                .child("Reload config.lua"),
                        )
                        .when(!snap.ui_overrides.is_empty(), |row| {
                            row.child(
                                div()
                                    .id("settings-reset-all-ui")
                                    .role(Role::Button)
                                    .cursor_pointer()
                                    .h(px(28.))
                                    .px(px(12.))
                                    .rounded(px(6.))
                                    .border_1()
                                    .border_color(rgb(theme.hairline))
                                    .bg(rgb(theme.background))
                                    .hover(move |s| s.bg(rgb(hover_bg)))
                                    .flex()
                                    .items_center()
                                    .text_size(px(theme.text_meta()))
                                    .text_color(rgb(theme.danger))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.reset_all_settings_ui_overrides(window, cx);
                                    }))
                                    .child(format!(
                                        "Reset {} UI override{}",
                                        snap.ui_overrides.len(),
                                        if snap.ui_overrides.len() == 1 {
                                            ""
                                        } else {
                                            "s"
                                        }
                                    )),
                            )
                        }),
                )
                .into_any_element(),
        ],
    )];

    if !snap.ui_overrides.is_empty() {
        let rows: Vec<AnyElement> = snap
            .ui_overrides
            .iter()
            .enumerate()
            .map(|(idx, (k, v))| {
                let key_clone = k.clone();
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.))
                    .py(px(6.))
                    .border_t_1()
                    .border_color(rgb(theme.hairline))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .min_w_0()
                            .child(
                                div()
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(11.5))
                                    .text_color(rgb(theme.foreground))
                                    .child(k.clone()),
                            )
                            .child(
                                div()
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(11.5))
                                    .text_color(rgb(theme.accent))
                                    .child(format!("= {v}")),
                            ),
                    )
                    .child(
                        div()
                            .id(("settings-clear-override", idx))
                            .role(Role::Button)
                            .cursor_pointer()
                            .px(px(8.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(rgb(theme.hairline))
                            .hover(move |s| s.bg(rgb(hover_bg)))
                            .text_size(px(11.))
                            .text_color(rgb(theme.muted))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.clear_settings_ui_override(&key_clone, window, cx);
                            }))
                            .child("Reset"),
                    )
                    .into_any_element()
            })
            .collect();
        cards.push(setting_card(
            "Active UI Overrides",
            "Saved in ui-preferences.toml. Reset any row to fall back to defaults or config.lua.",
            theme,
            rows,
        ));
    }

    cards
}

fn setting_card(
    title: &str,
    subtitle: &str,
    theme: &Theme,
    children: Vec<AnyElement>,
) -> AnyElement {
    div()
        .p(px(16.))
        .rounded(px(8.))
        .bg(rgb(theme.field))
        .border_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(theme.text_ui() + 0.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(subtitle.to_owned()),
                ),
        )
        .children(children)
        .into_any_element()
}

fn provenance_badge(source: &ValueSource, theme: &Theme) -> AnyElement {
    let (label, color) = match source {
        ValueSource::Default => ("Default", theme.muted),
        ValueSource::UiOverride { .. } => ("UI", theme.accent),
        ValueSource::LuaFile { .. } => ("Lua", theme.warning),
    };
    div()
        .flex_none()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .text_size(px(10.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(color))
        .child(label)
        .into_any_element()
}

fn setting_row(
    label: &str,
    description: &str,
    source: &ValueSource,
    control: AnyElement,
    theme: &Theme,
) -> AnyElement {
    div()
        .pt(px(10.))
        .border_t_1()
        .border_color(rgb(theme.hairline))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.foreground))
                                .child(label.to_owned()),
                        )
                        .child(provenance_badge(source, theme)),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(description.to_owned()),
                ),
        )
        .child(div().flex_none().child(control))
        .into_any_element()
}

fn toggle_pill(
    id: &'static str,
    active: bool,
    field: &'static str,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    div()
        .id(id)
        .role(Role::Switch)
        .aria_toggled(active)
        .cursor_pointer()
        .h(px(26.))
        .px(px(10.))
        .rounded(px(6.))
        .border_1()
        .border_color(rgb(if active { theme.accent } else { theme.hairline }))
        .bg(rgb(if active {
            theme.selection
        } else {
            theme.background
        }))
        .hover(move |s| if active { s } else { s.bg(rgb(hover_bg)) })
        .flex()
        .items_center()
        .gap(px(6.))
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(if active {
            theme.foreground
        } else {
            theme.muted
        }))
        .on_click(cx.listener(move |this, _, window, cx| {
            this.set_settings_bool(field, !active, window, cx);
        }))
        .child(
            div()
                .w(px(7.))
                .h(px(7.))
                .rounded(px(99.))
                .bg(rgb(if active { theme.accent } else { theme.muted })),
        )
        .child(if active { "On" } else { "Off" })
        .into_any_element()
}

fn segmented_str_control(
    id_prefix: &'static str,
    field: &'static str,
    current: &str,
    options: &[(&'static str, &'static str)],
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let fg = theme.foreground;
    div()
        .flex()
        .items_center()
        .gap(px(3.))
        .p(px(2.))
        .rounded(px(6.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .children(options.iter().enumerate().map(|(idx, &(value, label))| {
            let active = current == value;
            div()
                .id((SharedString::from(id_prefix), idx))
                .role(Role::Button)
                .cursor_pointer()
                .h(px(22.))
                .px(px(8.))
                .rounded(px(4.))
                .bg(rgb(if active {
                    theme.selection
                } else {
                    theme.background
                }))
                .border_1()
                .border_color(rgb(if active {
                    theme.accent
                } else {
                    theme.background
                }))
                .hover(move |s| {
                    if active {
                        s
                    } else {
                        s.bg(rgb(hover_bg)).text_color(rgb(fg))
                    }
                })
                .flex()
                .items_center()
                .text_size(px(11.))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(rgb(if active {
                    theme.foreground
                } else {
                    theme.muted
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_settings_str(field, value, window, cx);
                }))
                .child(label)
        }))
        .into_any_element()
}

fn segmented_u64_control(
    id_prefix: &'static str,
    field: &'static str,
    current: u64,
    options: &[(u64, &'static str)],
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let fg = theme.foreground;
    div()
        .flex()
        .items_center()
        .gap(px(3.))
        .p(px(2.))
        .rounded(px(6.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .children(options.iter().enumerate().map(|(idx, &(value, label))| {
            let active = current == value;
            div()
                .id((SharedString::from(id_prefix), idx))
                .role(Role::Button)
                .cursor_pointer()
                .h(px(22.))
                .px(px(8.))
                .rounded(px(4.))
                .bg(rgb(if active {
                    theme.selection
                } else {
                    theme.background
                }))
                .border_1()
                .border_color(rgb(if active {
                    theme.accent
                } else {
                    theme.background
                }))
                .hover(move |s| {
                    if active {
                        s
                    } else {
                        s.bg(rgb(hover_bg)).text_color(rgb(fg))
                    }
                })
                .flex()
                .items_center()
                .text_size(px(11.))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(rgb(if active {
                    theme.foreground
                } else {
                    theme.muted
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_settings_u64(field, value, window, cx);
                }))
                .child(label)
        }))
        .into_any_element()
}

fn render_font_size_stepper(current: u32, theme: &Theme, cx: &Context<Shell>) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let dec = current.saturating_sub(1).max(12);
    let inc = (current + 1).min(32);
    div()
        .flex()
        .items_center()
        .gap(px(4.))
        .child(
            div()
                .id("settings-font-dec")
                .role(Role::Button)
                .cursor_pointer()
                .w(px(24.))
                .h(px(24.))
                .rounded(px(5.))
                .border_1()
                .border_color(rgb(theme.hairline))
                .bg(rgb(theme.background))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(rgb(theme.foreground))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_settings_u64("reader.font_size", u64::from(dec), window, cx);
                }))
                .child("−"),
        )
        .child(
            div()
                .w(px(46.))
                .text_center()
                .font_family(theme.font_mono.clone())
                .text_size(px(11.5))
                .text_color(rgb(theme.foreground))
                .child(format!("{current} px")),
        )
        .child(
            div()
                .id("settings-font-inc")
                .role(Role::Button)
                .cursor_pointer()
                .w(px(24.))
                .h(px(24.))
                .rounded(px(5.))
                .border_1()
                .border_color(rgb(theme.hairline))
                .bg(rgb(theme.background))
                .hover(move |s| s.bg(rgb(hover_bg)))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(rgb(theme.foreground))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_settings_u64("reader.font_size", u64::from(inc), window, cx);
                }))
                .child("+"),
        )
        .into_any_element()
}

fn render_workspace_placement_toggle(
    current: WorkspaceSwitcherPlacement,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let fg = theme.foreground;
    let items = [
        (WorkspaceSwitcherPlacement::RailTop, "Rail top"),
        (WorkspaceSwitcherPlacement::Topbar, "Top bar"),
        (WorkspaceSwitcherPlacement::RailBottom, "Rail bottom"),
    ];
    div()
        .flex()
        .items_center()
        .gap(px(3.))
        .p(px(2.))
        .rounded(px(6.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .children(items.into_iter().enumerate().map(|(idx, (place, label))| {
            let active = place == current;
            div()
                .id(("settings-ws-place", idx))
                .role(Role::Button)
                .cursor_pointer()
                .h(px(22.))
                .px(px(8.))
                .rounded(px(4.))
                .bg(rgb(if active {
                    theme.selection
                } else {
                    theme.background
                }))
                .border_1()
                .border_color(rgb(if active {
                    theme.accent
                } else {
                    theme.background
                }))
                .hover(move |s| {
                    if active {
                        s
                    } else {
                        s.bg(rgb(hover_bg)).text_color(rgb(fg))
                    }
                })
                .flex()
                .items_center()
                .text_size(px(11.))
                .text_color(rgb(if active {
                    theme.foreground
                } else {
                    theme.muted
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_workspace_switcher_placement(place, cx);
                }))
                .child(label)
        }))
        .into_any_element()
}

fn render_ram_preset_buttons(
    current_label: &str,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let hover_bg = theme.hover_fill();
    let fg = theme.foreground;
    let presets = [
        (omasium_ram::MemoryPreset::Light, "Light"),
        (omasium_ram::MemoryPreset::Balanced, "Balanced"),
        (omasium_ram::MemoryPreset::Performance, "Performance"),
    ];
    div()
        .flex()
        .items_center()
        .gap(px(3.))
        .p(px(2.))
        .rounded(px(6.))
        .bg(rgb(theme.background))
        .border_1()
        .border_color(rgb(theme.hairline))
        .children(
            presets
                .into_iter()
                .enumerate()
                .map(|(idx, (preset, label))| {
                    let active = current_label.eq_ignore_ascii_case(label);
                    div()
                        .id(("settings-ram-preset", idx))
                        .role(Role::Button)
                        .cursor_pointer()
                        .h(px(22.))
                        .px(px(8.))
                        .rounded(px(4.))
                        .bg(rgb(if active {
                            theme.selection
                        } else {
                            theme.background
                        }))
                        .border_1()
                        .border_color(rgb(if active {
                            theme.accent
                        } else {
                            theme.background
                        }))
                        .hover(move |s| {
                            if active {
                                s
                            } else {
                                s.bg(rgb(hover_bg)).text_color(rgb(fg))
                            }
                        })
                        .flex()
                        .items_center()
                        .text_size(px(11.))
                        .text_color(rgb(if active {
                            theme.foreground
                        } else {
                            theme.muted
                        }))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.set_memory_preset(preset, cx);
                            this.show_toast(format!("RAM preset: {label}"), window, cx);
                        }))
                        .child(label)
                }),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_sections_cycle_cleanly_forward_and_backward() {
        let mut s = SettingsSection::General;
        for _ in 0..SettingsSection::ALL.len() {
            s = s.step(false);
        }
        assert_eq!(s, SettingsSection::General);
        assert_eq!(
            SettingsSection::General.step(true),
            SettingsSection::LuaConfig
        );
    }
}
