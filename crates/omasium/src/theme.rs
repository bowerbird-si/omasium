//! Read the active Omarchy palette without modifying desktop configuration.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gpui::{App, AppContext, BoxShadow, Global, Rgba, SharedString, point, px, rgb, rgba};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use toml::Table;

#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    pub background: u32,
    pub field: u32,
    pub foreground: u32,
    pub secondary: u32,
    pub border: u32,
    pub accent: u32,
    pub selection: u32,
    pub sun: u32,
    pub font: SharedString,
    pub size: f32,
    pub font_sans: SharedString,
    pub font_serif: SharedString,
    pub font_mono: SharedString,
    pub wash: u32,
    pub hairline: u32,
    pub muted: u32,
    pub danger: u32,
    pub warning: u32,
    pub success: u32,
    pub info: u32,
    pub ansi: [u32; 16],
    /// Optional explicit Omarchy light/dark mode override (`light.mode` marker or `colors.toml` `mode`).
    pub light_mode_override: Option<bool>,
}

impl Global for Theme {}

impl Default for Theme {
    // Gruvbox is also the fallback outside Omarchy.
    fn default() -> Self {
        let background = 0x282828;
        let field = 0x1e1e1e;
        let foreground = 0xd4be98;
        let secondary = 0xbdae93;
        let border = 0x665c54;
        let accent = 0x7daea3;
        let selection = 0x504945;
        let sun = 0xd8a657;
        let danger = 0xea6962;
        let warning = 0xd8a657;
        let success = 0xa9b665;
        let info = 0x7daea3;
        let ansi = [
            0x161616, // 0: black
            danger,   // 1: red
            success,  // 2: green
            warning,  // 3: yellow
            info,     // 4: blue
            0xd3869b, // 5: magenta
            0x89b482, // 6: cyan
            secondary, border, // 8: bright black
            danger, success, warning, info, 0xd3869b, 0x89b482,
            foreground, // 15: bright white
        ];
        Self {
            background,
            field,
            foreground,
            secondary,
            border,
            accent,
            selection,
            sun,
            font: "sans-serif".into(),
            size: 12.,
            font_sans: "sans-serif".into(),
            font_serif: "serif".into(),
            font_mono: "monospace".into(),
            wash: Self::mix_rgb(background, accent, 0.14),
            hairline: Self::mix_rgb(field, border, 0.50),
            muted: Self::mix_rgb(secondary, field, 0.25),
            danger,
            warning,
            success,
            info,
            ansi,
            light_mode_override: None,
        }
    }
}

impl Theme {
    /// Linearly mix `tint` into `base` in RGB space (`ratio = 0.0` -> `base`, `1.0` -> `tint`).
    #[must_use]
    pub fn mix_rgb(base: u32, tint: u32, ratio: f32) -> u32 {
        let t = ratio.clamp(0.0, 1.0);
        let inv = 1.0 - t;
        let blend = |shift: u32| -> u32 {
            let a = ((base >> shift) & 0xff) as f32;
            let b = ((tint >> shift) & 0xff) as f32;
            (a * inv + b * t).round().clamp(0.0, 255.0) as u32
        };
        (blend(16) << 16) | (blend(8) << 8) | blend(0)
    }

    /// True when the active palette background has light luminance (e.g. Flexoki Light, Catppuccin Latte)
    /// or Omarchy's active theme explicitly marks light mode (`light.mode` / `mode = "light"`).
    #[must_use]
    pub fn is_light(&self) -> bool {
        self.light_mode_override
            .unwrap_or_else(|| rgb_luminance(self.background) > 0.5)
    }

    /// True when the active palette is dark (luminance-based, respecting Omarchy's `light.mode` marker).
    #[must_use]
    pub fn is_dark(&self) -> bool {
        !self.is_light()
    }

    /// Warm backdrop scrim tuned for dark and light themes (`#100e0c99` dark / `#1c1b1a2e` light).
    #[must_use]
    pub fn scrim_warm(&self) -> Rgba {
        if self.is_light() {
            rgba(0x1c1b1a2e)
        } else {
            rgba(0x100e0c99)
        }
    }

    /// Subtle hover fill for unselected list rows, distinct from the selected `wash` + accent bar.
    #[must_use]
    pub fn hover_fill(&self) -> u32 {
        Self::mix_rgb(self.background, self.selection, 0.45)
    }

    /// Distinct theme-harmonized accent color for agent-controlled tabs (uses palette magenta
    /// `ansi[5]`, falling back to cyan `ansi[6]` if `ansi[5]` matches the primary `accent`).
    #[must_use]
    pub fn agent_accent(&self) -> u32 {
        let candidate = self.ansi[5];
        if candidate != self.accent {
            candidate
        } else {
            self.ansi[6]
        }
    }

    /// Subtle background tint for tabs currently driven by an automation agent.
    #[must_use]
    pub fn agent_wash(&self) -> u32 {
        Self::mix_rgb(
            self.background,
            self.agent_accent(),
            if self.is_light() { 0.14 } else { 0.16 },
        )
    }

    /// Crisp border color for agent-controlled tab rows and badges.
    #[must_use]
    pub fn agent_border(&self) -> u32 {
        Self::mix_rgb(
            self.background,
            self.agent_accent(),
            if self.is_light() { 0.42 } else { 0.48 },
        )
    }

    /// Quiet floating elevation shadow matching `0 22px 65px` (~40% black dark / warm light).
    #[must_use]
    pub fn card_shadow(&self) -> Vec<BoxShadow> {
        vec![BoxShadow {
            color: if self.is_light() {
                rgba(0x312f293d).into()
            } else {
                rgba(0x00000066).into()
            },
            offset: point(px(0.), px(22.)),
            blur_radius: px(65.),
            spread_radius: px(0.),
            inset: false,
        }]
    }

    /// Quiet label / metadata / section-header size (`>= 11 px`).
    #[must_use]
    pub fn text_meta(&self) -> f32 {
        (self.size - 1.0).max(11.0)
    }

    /// Standard UI control and row body size.
    #[must_use]
    pub fn text_ui(&self) -> f32 {
        self.size
    }

    /// Slightly emphasized panel/card title size.
    #[must_use]
    pub fn text_title(&self) -> f32 {
        self.size + 1.0
    }

    fn from_palette(palette: &Table) -> Option<Self> {
        let color = |key: &str| {
            let hex = palette.get(key)?.as_str()?.strip_prefix('#')?;
            if hex.len() != 6 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()
        };
        let background = color("background")?;
        let foreground = color("foreground")?;
        let accent = color("accent")?;
        let field = color("dark_background").unwrap_or(background);
        let secondary = color("light_foreground").unwrap_or(foreground);
        let border = color("muted").unwrap_or(accent);
        let selection = color("selection").unwrap_or(accent);
        let sun = color("yellow")
            .or_else(|| color("color3"))
            .unwrap_or(accent);

        let explicit_light = palette.get("mode").and_then(|v| v.as_str()).and_then(|m| {
            if m.eq_ignore_ascii_case("light") {
                Some(true)
            } else if m.eq_ignore_ascii_case("dark") {
                Some(false)
            } else {
                None
            }
        });
        let is_light = explicit_light.unwrap_or_else(|| rgb_luminance(background) > 0.5);

        let (fb_danger, fb_warning, fb_success, fb_magenta, fb_cyan) = if is_light {
            (0xac3029, 0x855200, 0x526715, 0x953865, 0x11675f)
        } else {
            (0xea6962, 0xd8a657, 0xa9b665, 0xd3869b, 0x89b482)
        };

        let danger = color("color1")
            .or_else(|| color("red"))
            .unwrap_or(fb_danger);
        let success = color("color2")
            .or_else(|| color("green"))
            .unwrap_or(fb_success);
        let warning = color("color3")
            .or_else(|| color("yellow"))
            .unwrap_or(fb_warning);
        let info = color("color4").or_else(|| color("blue")).unwrap_or(accent);
        let magenta = color("color5")
            .or_else(|| color("magenta"))
            .unwrap_or(fb_magenta);
        let cyan = color("color6").or_else(|| color("cyan")).unwrap_or(fb_cyan);

        let ansi = [
            color("color0")
                .or_else(|| color("darker_background"))
                .unwrap_or(field),
            danger,
            success,
            warning,
            info,
            magenta,
            cyan,
            color("color7").unwrap_or(secondary),
            color("color8")
                .or_else(|| color("dark_foreground"))
                .unwrap_or(border),
            color("color9")
                .or_else(|| color("bright_red"))
                .unwrap_or(danger),
            color("color10")
                .or_else(|| color("bright_green"))
                .unwrap_or(success),
            color("color11")
                .or_else(|| color("bright_yellow"))
                .unwrap_or(warning),
            color("color12")
                .or_else(|| color("bright_blue"))
                .unwrap_or(info),
            color("color13")
                .or_else(|| color("bright_magenta"))
                .unwrap_or(magenta),
            color("color14")
                .or_else(|| color("bright_cyan"))
                .unwrap_or(cyan),
            color("color15")
                .or_else(|| color("bright_foreground"))
                .unwrap_or(foreground),
        ];

        Some(Self {
            background,
            foreground,
            accent,
            field,
            secondary,
            border,
            selection,
            sun,
            wash: Self::mix_rgb(background, accent, 0.14),
            hairline: Self::mix_rgb(field, border, 0.50),
            muted: Self::mix_rgb(secondary, field, 0.25),
            danger,
            warning,
            success,
            info,
            ansi,
            light_mode_override: explicit_light,
            ..Self::default()
        })
    }

    fn apply_shell(&mut self, shell: &Table) {
        if let Some(size) = shell.get("font").and_then(|f| f.get("base-size")) {
            let size = size
                .as_float()
                .or_else(|| size.as_integer().map(|n| n as f64));
            if let Some(n) = size.map(|n| n as f32).filter(|n| n.is_finite() && *n > 0.) {
                self.size = n;
            }
        }
    }

    pub fn install(self, cx: &mut App) {
        let colors = &mut gpui_base::Theme::global_mut(cx).tokens.colors;
        colors.foreground = rgb(self.foreground).into();
        colors.surface = rgb(self.field).into();
        colors.selection = rgb(self.selection).into();
        colors.muted_foreground = rgb(self.muted).into();
        cx.set_global(self);
        cx.refresh_windows();
    }
}

pub(crate) fn rgb_luminance(hex: u32) -> f32 {
    let channel = |shift: u32| -> f32 {
        let s = (((hex >> shift) & 0xff) as f32) / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

fn resolve_fc_family(generic: &str, fallback: &'static str) -> SharedString {
    if let Ok(output) = Command::new("fc-match")
        .args(["-f", "%{family[0]}", generic])
        .output()
        && output.status.success()
    {
        let resolved = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !resolved.is_empty() {
            return resolved.into();
        }
    }
    fallback.into()
}

struct Paths {
    current: PathBuf,
    config: PathBuf,
}

impl Paths {
    fn discover() -> Option<Self> {
        let home = env::home_dir()?;
        let xdg = |name, fallback: &str| {
            env::var_os(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| home.join(fallback))
        };
        Some(Self {
            current: xdg("XDG_STATE_HOME", ".local/state").join("omarchy/current"),
            config: xdg("XDG_CONFIG_HOME", ".config"),
        })
    }

    fn read(&self) -> Option<Theme> {
        let active = self.current.join("theme");
        let text = fs::read_to_string(active.join("colors.toml")).ok()?;
        let mut theme = Theme::from_palette(&text.parse().ok()?)?;
        if active.join("light.mode").exists() {
            theme.light_mode_override = Some(true);
        }
        for path in [
            active.join("shell.toml"),
            self.config.join("omarchy/shell.toml"),
        ] {
            match fs::read_to_string(path) {
                Ok(content) => theme.apply_shell(&content.parse().ok()?),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => return None,
            }
        }
        theme.font_sans = resolve_fc_family("sans-serif", "sans-serif");
        theme.font_serif = resolve_fc_family("serif", "serif");
        theme.font_mono = resolve_fc_family("monospace", "monospace");
        theme.font = theme.font_sans.clone();
        Some(theme)
    }

    fn watch(&self, tx: async_channel::Sender<()>) -> notify::Result<RecommendedWatcher> {
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            if let Ok(event) = result
                && !event.kind.is_access()
                && event.paths.iter().any(|path| is_theme_file(path))
            {
                // Coalesce the bursts of renames during an Omarchy theme swap.
                let _ = tx.try_send(());
            }
        })?;
        // Watch the parent because Omarchy replaces the entire theme directory.
        watcher.watch(&self.current, RecursiveMode::Recursive)?;
        for dir in ["omarchy", "fontconfig"].map(|name| self.config.join(name)) {
            if dir.is_dir() {
                watcher.watch(&dir, RecursiveMode::NonRecursive)?;
            }
        }
        Ok(watcher)
    }
}

fn is_theme_file(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some(
            "theme"
                | "theme.generation"
                | "colors.toml"
                | "light.mode"
                | "shell.toml"
                | "fonts.conf"
        )
    )
}

pub fn init(cx: &mut App) {
    Theme::default().install(cx);
    let Some(paths) = Paths::discover() else {
        return;
    };
    let (tx, rx) = async_channel::bounded(1);
    let _ = tx.try_send(());
    let watcher = paths
        .watch(tx)
        .map_err(|e| eprintln!("omasium: cannot watch theme: {e}"));
    let paths = std::sync::Arc::new(paths);
    cx.spawn(async move |cx| {
        let _watcher = watcher;
        while rx.recv().await.is_ok() {
            let paths = paths.clone();
            let theme = cx.background_spawn(async move { paths.read() }).await;
            if let Some(theme) = theme {
                cx.update(|cx| {
                    if *cx.global::<Theme>() != theme {
                        theme.install(cx);
                    }
                });
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_palette_and_user_scale_override() {
        let palette = "background='#FFFCF0'\nforeground='#100f0f'\naccent='#205ea6'";
        let mut theme = Theme::from_palette(&palette.parse().unwrap()).unwrap();
        assert_eq!(theme.background, 0xfffcf0);
        assert_eq!(theme.secondary, 0x100f0f);
        theme.apply_shell(&"font.base-size = 13".parse().unwrap());
        theme.apply_shell(&"font.base-size = 15.5".parse().unwrap());
        for invalid in ["0", "-1", "inf", "1e90"] {
            theme.apply_shell(&format!("font.base-size = {invalid}").parse().unwrap());
        }
        assert_eq!(theme.size, 15.5);
    }

    #[test]
    fn invalid_or_half_written_palette_cannot_replace_the_active_theme() {
        for palette in [
            "",
            "background='#123456'",
            "background='#FFFCF0'\nforeground='#100f0f'\naccent='#xxxyyy'",
        ] {
            assert!(Theme::from_palette(&palette.parse().unwrap()).is_none());
        }
    }

    #[test]
    fn derived_tokens_ansi_palette_and_type_scale_helpers() {
        let palette = r##"
            mode = "dark"
            background = "#282828"
            dark_background = "#1e1e1e"
            darker_background = "#161616"
            foreground = "#d4be98"
            light_foreground = "#bdae93"
            muted = "#665c54"
            accent = "#7daea3"
            selection = "#504945"
            red = "#ea6962"
            green = "#a9b665"
            yellow = "#d8a657"
            blue = "#7daea3"
            magenta = "#d3869b"
            cyan = "#89b482"
        "##;
        let theme = Theme::from_palette(&palette.parse().unwrap()).unwrap();
        assert!(!theme.is_light());
        assert_eq!(theme.wash, Theme::mix_rgb(0x282828, 0x7daea3, 0.14));
        assert_eq!(theme.hairline, Theme::mix_rgb(0x1e1e1e, 0x665c54, 0.50));
        assert_eq!(theme.muted, Theme::mix_rgb(0xbdae93, 0x1e1e1e, 0.25));
        assert_eq!(theme.danger, 0xea6962);
        assert_eq!(theme.success, 0xa9b665);
        assert_eq!(theme.warning, 0xd8a657);
        assert_eq!(theme.info, 0x7daea3);
        assert_eq!(theme.ansi[0], 0x161616);
        assert_eq!(theme.ansi[1], 0xea6962);
        assert_eq!(theme.ansi[2], 0xa9b665);
        assert_eq!(theme.ansi[3], 0xd8a657);
        assert_eq!(theme.ansi[4], 0x7daea3);
        assert_eq!(theme.ansi[5], 0xd3869b);
        assert_eq!(theme.ansi[6], 0x89b482);
        assert_eq!(theme.ansi[15], 0xd4be98);
        assert_eq!(theme.scrim_warm(), rgba(0x100e0c99));
        assert_eq!(theme.text_meta(), 11.0);
        assert_eq!(theme.text_ui(), 12.0);
        assert_eq!(theme.text_title(), 13.0);

        // Explicit color0..color15 ANSI keys override named fallbacks.
        let ansi_palette = r##"
            background = "#fffcf0"
            foreground = "#100f0f"
            accent = "#205ea6"
            color0 = "#f2efe4"
            color1 = "#af3029"
            color2 = "#66800b"
            color3 = "#ad8301"
            color4 = "#205ea6"
            color15 = "#100f0f"
        "##;
        let light = Theme::from_palette(&ansi_palette.parse().unwrap()).unwrap();
        assert!(light.is_light());
        assert_eq!(light.scrim_warm(), rgba(0x1c1b1a2e));
        assert_eq!(light.danger, 0xaf3029);
        assert_eq!(light.success, 0x66800b);
        assert_eq!(light.warning, 0xad8301);
        assert_eq!(light.info, 0x205ea6);
        assert_eq!(light.ansi[0], 0xf2efe4);
        assert_eq!(light.ansi[15], 0x100f0f);
    }

    #[test]
    fn mix_rgb_clamps_and_blends_channels_linearly() {
        assert_eq!(Theme::mix_rgb(0x000000, 0xffffff, 0.0), 0x000000);
        assert_eq!(Theme::mix_rgb(0x000000, 0xffffff, 1.0), 0xffffff);
        assert_eq!(Theme::mix_rgb(0x000000, 0xffffff, 0.5), 0x808080);
        assert_eq!(Theme::mix_rgb(0x102030, 0xf0e0d0, -0.5), 0x102030);
        assert_eq!(Theme::mix_rgb(0x102030, 0xf0e0d0, 2.0), 0xf0e0d0);
    }

    #[test]
    fn is_dark_detects_luminance_and_respects_explicit_mode_marker() {
        let dark = Theme::default();
        assert!(dark.is_dark());
        assert!(!dark.is_light());

        let light_palette = "background='#FFFCF0'\nforeground='#100f0f'\naccent='#205ea6'";
        let light = Theme::from_palette(&light_palette.parse().unwrap()).unwrap();
        assert!(!light.is_dark());
        assert!(light.is_light());

        // Explicit `mode = "light"` / `light.mode` marker overrides mid-tone luminance cleanly.
        let mut mid = Theme {
            background: 0x555555,
            light_mode_override: None,
            ..Theme::default()
        };
        assert!(mid.is_dark());
        mid.light_mode_override = Some(true);
        assert!(!mid.is_dark());
        assert!(mid.is_light());
        mid.light_mode_override = Some(false);
        assert!(mid.is_dark());

        // `light.mode` is recognized as a watched Omarchy theme file.
        assert!(is_theme_file(Path::new(
            "/tmp/omarchy/current/theme/light.mode"
        )));
    }

    #[test]
    fn agent_tab_palette_stays_distinct_from_primary_accent() {
        let dark = Theme::default();
        assert_ne!(dark.agent_accent(), dark.accent);
        assert_ne!(dark.agent_wash(), dark.background);
        assert_ne!(dark.agent_border(), dark.background);

        let mut magenta_accent = Theme::default();
        magenta_accent.accent = magenta_accent.ansi[5];
        assert_eq!(magenta_accent.agent_accent(), magenta_accent.ansi[6]);
        assert_ne!(magenta_accent.agent_accent(), magenta_accent.accent);
    }
}
