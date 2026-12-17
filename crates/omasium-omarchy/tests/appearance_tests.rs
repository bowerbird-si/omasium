use omasium_omarchy::{
    AppearanceAdapter, AppearancePaths, AppearanceReloadResult, BuiltinTheme, HyprlandAppearance,
    Rgb, SecurityLevel, StaticFontResolver, StaticRoundingProvider, SupervisionRole, ThemeMode,
    ThemeSource,
};
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

const GRUVBOX_COLORS: &str = r##"
mode = "dark"
accent = "#7daea3"
selection = "#504945"
muted = "#665c54"
background = "#282828"
dark_background = "#1e1e1e"
darker_background = "#161616"
lighter_background = "#3c3836"
foreground = "#d4be98"
dark_foreground = "#7c6f64"
light_foreground = "#bdae93"
bright_foreground = "#d4be98"
red = "#ea6962"
yellow = "#d8a657"
orange = "#e1875c"
green = "#a9b665"
cyan = "#89b482"
blue = "#7daea3"
magenta = "#d3869b"
brown = "#70432e"
"##;

const TOKYO_NIGHT_COLORS: &str = r##"
mode = "dark"
accent = "#7aa2f7"
selection = "#292e42"
muted = "#414868"
background = "#1a1b26"
dark_background = "#13141c"
darker_background = "#0e0e14"
lighter_background = "#24283b"
foreground = "#a9b1d6"
dark_foreground = "#565f89"
light_foreground = "#b4bee6"
bright_foreground = "#c0caf5"
red = "#f7768e"
yellow = "#e0af68"
orange = "#eb927b"
green = "#9ece6a"
cyan = "#449dab"
blue = "#7aa2f7"
magenta = "#ad8ee6"
brown = "#75493d"
"##;

const FLEXOKI_LIGHT_COLORS: &str = r##"
mode = "light"
accent = "#205EA6"
selection = "#CECDC3"
muted = "#B7B5AC"
background = "#FFFCF0"
dark_background = "#f2efe4"
darker_background = "#e5e2d8"
lighter_background = "#E6E4D9"
foreground = "#100F0F"
dark_foreground = "#878580"
light_foreground = "#403E3C"
bright_foreground = "#100F0F"
red = "#D14D41"
yellow = "#D0A215"
orange = "#d0772b"
green = "#879A39"
cyan = "#3AA99F"
blue = "#205EA6"
magenta = "#CE5D97"
brown = "#683b15"
"##;

const THEME_SHELL_TOML: &str = r##"
[hyprland]
active-border = "rgba(7daea3ff) rgba(a9b665ff) 45deg"
active-border-foreground = "#d4be98"

[controls]
focus-border = "hyprland.active-border"
focus-border-width = "2 3"
selected-fill-alpha = 0.20

[spacing]
scale = 1.0
scale-with-font = true
popup-padding = 14

[font]
base-size = 12

[popups]
background = "#282828"
border = "hyprland.active-border"
border-width = 2
"##;

const USER_SHELL_OVERRIDE: &str = r##"
[font]
base-size = 15.5
heading = 22

[spacing]
scale = 1.25
popup-padding = 20

[controls]
focus-border-width-left = 4
"##;

fn setup_fixture_dirs() -> (TempDir, AppearancePaths) {
    let dir = TempDir::new().expect("tempdir");
    let current = dir.path().join("state/omarchy/current");
    let user_cfg = dir.path().join("config/omarchy");
    let fontcfg = dir.path().join("config/fontconfig");
    fs::create_dir_all(current.join("theme")).unwrap();
    fs::create_dir_all(&user_cfg).unwrap();
    fs::create_dir_all(&fontcfg).unwrap();
    let paths = AppearancePaths::new(current, user_cfg, Some(fontcfg));
    (dir, paths)
}

#[test]
fn loads_gruvbox_tokyo_night_and_flexoki_light_fixtures_with_overrides() {
    let (_tmp, paths) = setup_fixture_dirs();
    fs::write(paths.colors_toml(), GRUVBOX_COLORS).unwrap();
    fs::write(paths.theme_shell_toml(), THEME_SHELL_TOML).unwrap();
    fs::write(paths.user_shell_toml(), USER_SHELL_OVERRIDE).unwrap();
    fs::write(paths.theme_name_file(), "gruvbox\n").unwrap();
    fs::write(paths.generation_file(), "1001-abc\n").unwrap();

    let adapter = AppearanceAdapter::new(
        paths.clone(),
        BuiltinTheme::Gruvbox,
        Arc::new(StaticFontResolver::default()),
        Some(Arc::new(StaticRoundingProvider(HyprlandAppearance {
            rounding: 8,
            border_size: 2,
        }))),
    );

    let gruvbox = adapter.current();
    assert_eq!(gruvbox.source, ThemeSource::OmarchyLive);
    assert_eq!(gruvbox.theme_name.as_deref(), Some("gruvbox"));
    assert_eq!(gruvbox.generation.as_deref(), Some("1001-abc"));
    assert_eq!(gruvbox.mode, ThemeMode::Dark);
    assert_eq!(gruvbox.palette.background, Rgb(0x282828));
    assert_eq!(gruvbox.palette.accent, Rgb(0x7daea3));
    assert_eq!(gruvbox.typography.mono_family, "JetBrainsMono Nerd Font");
    assert_eq!(gruvbox.typography.ui_family, "Inter");
    assert_eq!(gruvbox.typography.base_size, 15.5);
    assert_eq!(gruvbox.typography.heading_px(), 22.0);
    assert_eq!(gruvbox.spacing.scale, 1.25);
    assert_eq!(
        gruvbox
            .spacing
            .popup_padding_px(gruvbox.typography.base_size),
        20.0
    );
    assert_eq!(gruvbox.controls.focus.border_width.top, 2.0);
    assert_eq!(gruvbox.controls.focus.border_width.left, 4.0);
    assert_eq!(gruvbox.surfaces.popup_border.rgb, Rgb(0x7daea3));
    assert_eq!(gruvbox.hyprland.rounding, 8);
    assert_eq!(gruvbox.semantic.corner_radius, 8.0);
    assert!(gruvbox.site_colors_independent);

    // Swap to Tokyo Night
    fs::write(paths.colors_toml(), TOKYO_NIGHT_COLORS).unwrap();
    fs::write(paths.theme_name_file(), "tokyo-night\n").unwrap();
    fs::write(paths.generation_file(), "1002-def\n").unwrap();
    let res = adapter.reload_now();
    let tokyo = match res {
        AppearanceReloadResult::Updated(t) => t,
        other => panic!("expected Updated for Tokyo Night, got {other:?}"),
    };
    assert_eq!(tokyo.mode, ThemeMode::Dark);
    assert_eq!(tokyo.palette.background, Rgb(0x1a1b26));
    assert_eq!(tokyo.palette.accent, Rgb(0x7aa2f7));
    assert_eq!(tokyo.theme_name.as_deref(), Some("tokyo-night"));

    // Swap to Flexoki Light
    fs::write(paths.colors_toml(), FLEXOKI_LIGHT_COLORS).unwrap();
    fs::write(paths.theme_name_file(), "flexoki-light\n").unwrap();
    fs::write(paths.generation_file(), "1003-ghi\n").unwrap();
    let flexoki = match adapter.reload_now() {
        AppearanceReloadResult::Updated(t) => t,
        other => panic!("expected Updated for Flexoki Light, got {other:?}"),
    };
    assert_eq!(flexoki.mode, ThemeMode::Light);
    assert_eq!(flexoki.preferred_color_scheme(), ThemeMode::Light);
    assert_eq!(flexoki.palette.background, Rgb(0xfffcf0));
    assert_eq!(flexoki.palette.foreground, Rgb(0x100f0f));
    assert_eq!(flexoki.palette.accent, Rgb(0x205ea6));
    // User override still layered on top after theme swap
    assert_eq!(flexoki.typography.base_size, 15.5);
    assert_eq!(flexoki.spacing.scale, 1.25);
}

#[test]
fn retains_last_valid_theme_across_missing_and_malformed_files() {
    let (_tmp, paths) = setup_fixture_dirs();
    fs::write(paths.colors_toml(), GRUVBOX_COLORS).unwrap();
    fs::write(paths.theme_name_file(), "gruvbox").unwrap();

    let adapter = AppearanceAdapter::new(
        paths.clone(),
        BuiltinTheme::Gruvbox,
        Arc::new(StaticFontResolver::default()),
        None,
    );
    let initial = adapter.current();
    assert_eq!(initial.palette.background, Rgb(0x282828));

    // Simulate Omarchy mid-swap removing the active theme directory completely.
    fs::remove_dir_all(paths.active_theme_dir()).unwrap();
    match adapter.reload_now() {
        AppearanceReloadResult::RetainedLastValid { theme, .. } => {
            assert_eq!(theme.palette.background, Rgb(0x282828));
        }
        other => panic!("expected RetainedLastValid when theme dir missing, got {other:?}"),
    }

    // Half-written / syntactically malformed colors.toml
    fs::create_dir_all(paths.active_theme_dir()).unwrap();
    fs::write(paths.colors_toml(), "background = \"#282828\"\naccent = ").unwrap();
    match adapter.reload_now() {
        AppearanceReloadResult::RetainedLastValid { theme, .. } => {
            assert_eq!(theme.palette.background, Rgb(0x282828));
        }
        other => panic!("expected RetainedLastValid on broken TOML, got {other:?}"),
    }

    // Invalid hex color value
    fs::write(
        paths.colors_toml(),
        "background = \"#111111\"\nforeground = \"#eeeeee\"\naccent = \"#zzzzzz\"\n",
    )
    .unwrap();
    assert!(matches!(
        adapter.reload_now(),
        AppearanceReloadResult::RetainedLastValid { .. }
    ));

    // Valid colors.toml but malformed user shell.toml retains last valid theme
    fs::write(paths.colors_toml(), TOKYO_NIGHT_COLORS).unwrap();
    fs::write(paths.user_shell_toml(), "[font\nbase-size = 14").unwrap();
    match adapter.reload_now() {
        AppearanceReloadResult::RetainedLastValid { theme, .. } => {
            assert_eq!(theme.palette.background, Rgb(0x282828));
        }
        other => panic!("expected RetainedLastValid on broken user shell.toml, got {other:?}"),
    }

    // Valid user shell.toml with out-of-range numeric values ignores invalid fields gracefully
    fs::write(
        paths.user_shell_toml(),
        "[font]\nbase-size = -5\n[spacing]\nscale = 0\n",
    )
    .unwrap();
    match adapter.reload_now() {
        AppearanceReloadResult::Updated(t) => {
            assert_eq!(t.palette.background, Rgb(0x1a1b26));
            assert_eq!(t.typography.base_size, 12.0);
            assert_eq!(t.spacing.scale, 1.0);
        }
        other => panic!("expected recovery to Tokyo Night, got {other:?}"),
    }
}

#[test]
fn notify_watcher_emits_validated_updates_and_survives_theme_swap() {
    let (_tmp, paths) = setup_fixture_dirs();
    fs::write(paths.colors_toml(), GRUVBOX_COLORS).unwrap();
    fs::write(paths.generation_file(), "gen-1").unwrap();

    let adapter = AppearanceAdapter::new(
        paths.clone(),
        BuiltinTheme::Gruvbox,
        Arc::new(StaticFontResolver::default()),
        None,
    );
    let handle = adapter.watch().expect("start notify watcher");
    assert!(!handle.watched_paths().is_empty());

    // Write a corrupt intermediate file first (must NOT emit anything).
    fs::write(paths.colors_toml(), "not valid toml = [").unwrap();
    std::thread::sleep(Duration::from_millis(80));
    assert!(handle.updates().try_recv().is_err());
    assert_eq!(adapter.current().palette.background, Rgb(0x282828));

    // Complete swap to Flexoki Light and bump theme.generation.
    fs::write(paths.colors_toml(), FLEXOKI_LIGHT_COLORS).unwrap();
    fs::write(paths.theme_name_file(), "flexoki-light").unwrap();
    fs::write(paths.generation_file(), "gen-2").unwrap();

    let updated = futures_lite::future::block_on(async {
        let mut latest = None;
        for _ in 0..30 {
            if let Ok(theme) = handle.updates().try_recv() {
                latest = Some(theme);
                if latest
                    .as_ref()
                    .is_some_and(|t| t.palette.background == Rgb(0xfffcf0))
                {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        latest
    })
    .expect("watcher should emit updated Flexoki Light theme");

    assert_eq!(updated.mode, ThemeMode::Light);
    assert_eq!(updated.palette.background, Rgb(0xfffcf0));
    assert_eq!(adapter.current().palette.background, Rgb(0xfffcf0));
}

#[test]
fn semantic_palette_provides_redundant_shape_and_text_cues_across_builtin_themes() {
    for builtin in [
        BuiltinTheme::Gruvbox,
        BuiltinTheme::TokyoNight,
        BuiltinTheme::FlexokiLight,
    ] {
        let theme = builtin.build_theme();
        let sem = theme.semantic;

        // Primary foreground vs window background maintains readable contrast.
        assert!(
            sem.text_primary.contrast_ratio(sem.window_bg) >= 4.5,
            "contrast too low for {:?}",
            builtin
        );

        let working = sem.supervision_cue(SupervisionRole::Working);
        let waiting = sem.supervision_cue(SupervisionRole::Waiting);
        let problem = sem.supervision_cue(SupervisionRole::Problem);
        let human = sem.supervision_cue(SupervisionRole::HumanControl);

        assert_eq!(working.glyph, "▸");
        assert_eq!(working.short_label, "working");
        assert_eq!(waiting.glyph, "⏸");
        assert_eq!(waiting.short_label, "waiting");
        assert_eq!(problem.glyph, "●");
        assert_eq!(problem.short_label, "problem");
        assert_eq!(human.short_label, "You");
        assert_eq!(human.label, "Human control");
        // Every supervision state uses a distinct glyph (never color alone).
        assert_ne!(working.glyph, waiting.glyph);
        assert_ne!(waiting.glyph, problem.glyph);
        assert_ne!(problem.glyph, human.glyph);

        // Security cues: internal surfaces must NEVER show a network lock.
        let secure = sem.security_cue(SecurityLevel::Secure);
        let internal = sem.security_cue(SecurityLevel::Internal);
        let insecure = sem.security_cue(SecurityLevel::Insecure);
        assert!(secure.show_network_lock);
        assert!(!internal.show_network_lock);
        assert_eq!(insecure.glyph, "⚠");
        assert_eq!(insecure.label, "Not secure");

        // Active row, focus ring, and popup cues guarantee non-zero structural edges.
        assert!(sem.active_row_cue().edge_stripe_width >= 2.0);
        assert!(sem.focus_ring_cue().border_width >= 2.0);
        assert!(sem.popup_cue().border_width >= 1.0);
    }
}

#[test]
fn degrades_gracefully_outside_omarchy_and_infers_mode_when_omitted() {
    let dir = TempDir::new().unwrap();
    let paths = AppearancePaths::new(
        dir.path().join("missing/current"),
        dir.path().join("missing/omarchy"),
        None,
    );
    let adapter = AppearanceAdapter::new(
        paths,
        BuiltinTheme::Gruvbox,
        Arc::new(StaticFontResolver::default()),
        None,
    );
    assert_eq!(
        adapter.current().source,
        ThemeSource::BuiltinFallback(BuiltinTheme::Gruvbox)
    );
    let handle = adapter
        .watch()
        .expect("non-Omarchy watch must succeed quietly");
    assert!(handle.watched_paths().is_empty());

    // Minimal colors.toml without `mode` infers Light from luminance.
    let (_tmp, live_paths) = setup_fixture_dirs();
    fs::write(
        live_paths.colors_toml(),
        "background = '#FFFCF0'\nforeground = '#100F0F'\naccent = '#205EA6'\n",
    )
    .unwrap();
    let live = AppearanceAdapter::new(
        live_paths,
        BuiltinTheme::Gruvbox,
        Arc::new(StaticFontResolver::default()),
        None,
    );
    assert_eq!(live.current().mode, ThemeMode::Light);
    assert_eq!(live.current().palette.dark_background, Rgb(0xfffcf0));
}

#[test]
fn notify_watcher_survives_full_theme_directory_replacement() {
    let (_tmp, paths) = setup_fixture_dirs();
    fs::write(paths.colors_toml(), GRUVBOX_COLORS).unwrap();
    fs::write(paths.generation_file(), "swap-1").unwrap();

    let adapter = AppearanceAdapter::new(
        paths.clone(),
        BuiltinTheme::Gruvbox,
        Arc::new(StaticFontResolver::default()),
        None,
    );
    let handle = adapter.watch().expect("start notify watcher");

    // Simulate Omarchy removing `current/theme` and recreating it with Tokyo Night.
    fs::remove_dir_all(paths.active_theme_dir()).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(adapter.current().palette.background, Rgb(0x282828));

    fs::create_dir_all(paths.active_theme_dir()).unwrap();
    fs::write(paths.colors_toml(), TOKYO_NIGHT_COLORS).unwrap();
    fs::write(paths.generation_file(), "swap-2").unwrap();

    let updated = futures_lite::future::block_on(async {
        for _ in 0..30 {
            if let Ok(theme) = handle.updates().try_recv()
                && theme.palette.background == Rgb(0x1a1b26)
            {
                return Some(theme);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    })
    .expect("watcher should recover after full theme directory replacement");
    assert_eq!(updated.palette.background, Rgb(0x1a1b26));
}
