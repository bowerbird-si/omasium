//! Live Omarchy Appearance Adapter (`BWB-1534`, `BWB-1535`, `BWB-1536`).
//!
//! Reads the active Omarchy theme directory (`$XDG_STATE_HOME/omarchy/current/theme`
//! containing `colors.toml` and optional `shell.toml`), merges user overrides from
//! `$XDG_CONFIG_HOME/omarchy/shell.toml`, resolves fontconfig aliases and Hyprland
//! corner rounding, and maps everything into a [`SemanticPalette`] with shape and
//! text redundancy cues so browser chrome never relies on color alone.
//!
//! Theme swaps replace the theme directory on disk; [`AppearanceAdapter`] watches
//! the parent state directory and generation file via `notify` and retains the
//! last valid [`OmarchyTheme`] snapshot across temporarily missing, half-written,
//! or malformed files.

use crate::error::OmarchyError;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use toml::Table;

/// 24-bit sRGB color value (`0x00RRGGBB`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rgb(pub u32);

impl Rgb {
    /// Construct from explicit 8-bit RGB channels.
    #[must_use]
    pub const fn from_channels(r: u8, g: u8, b: u8) -> Self {
        Self(((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
    }

    /// Construct from a packed `0xRRGGBB` integer.
    #[must_use]
    pub const fn from_u32(raw: u32) -> Self {
        Self(raw & 0x00FF_FFFF)
    }

    /// Return the packed `0xRRGGBB` value.
    #[must_use]
    pub const fn to_u32(self) -> u32 {
        self.0
    }

    /// Red channel (`0..=255`).
    #[must_use]
    pub const fn r(self) -> u8 {
        ((self.0 >> 16) & 0xFF) as u8
    }

    /// Green channel (`0..=255`).
    #[must_use]
    pub const fn g(self) -> u8 {
        ((self.0 >> 8) & 0xFF) as u8
    }

    /// Blue channel (`0..=255`).
    #[must_use]
    pub const fn b(self) -> u8 {
        (self.0 & 0xFF) as u8
    }

    /// Format as lowercase `#rrggbb`.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("#{:06x}", self.0)
    }

    /// Parse `#RRGGBB` hex strings cleanly.
    #[must_use]
    pub fn from_hex(raw: &str) -> Option<Self> {
        let hex = raw.trim().strip_prefix('#')?;
        if hex.len() != 6 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(hex, 16).ok().map(Self)
    }

    /// Parse either `#RRGGBB`, `rgb(RRGGBB)`, `rgba(RRGGBBAA)`, or the leading
    /// stop of a Hyprland border gradient such as `"rgba(33ccffee) rgba(00ff99ee) 45deg"`.
    #[must_use]
    pub fn parse_omarchy_color(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if let Some(hex) = Self::from_hex(trimmed) {
            return Some(hex);
        }
        let first_token = trimmed.split_whitespace().next()?;
        if let Some(hex) = Self::from_hex(first_token) {
            return Some(hex);
        }
        if let Some(inner) = first_token
            .strip_prefix("rgba(")
            .and_then(|s| s.strip_suffix(')'))
        {
            if inner.len() == 8 && inner.bytes().all(|c| c.is_ascii_hexdigit()) {
                return u32::from_str_radix(&inner[..6], 16).ok().map(Self);
            }
            if inner.len() == 6 && inner.bytes().all(|c| c.is_ascii_hexdigit()) {
                return u32::from_str_radix(inner, 16).ok().map(Self);
            }
        }
        if let Some(inner) = first_token
            .strip_prefix("rgb(")
            .and_then(|s| s.strip_suffix(')'))
            && inner.len() == 6
            && inner.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return u32::from_str_radix(inner, 16).ok().map(Self);
        }
        None
    }

    /// Blend `self` (foreground) over `background` by `alpha` (`0.0..=1.0`).
    #[must_use]
    pub fn blend_over(self, background: Self, alpha: f32) -> Self {
        let a = alpha.clamp(0.0, 1.0);
        let inv = 1.0 - a;
        let mix = |fg: u8, bg: u8| -> u8 {
            (f32::from(fg) * a + f32::from(bg) * inv)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Self::from_channels(
            mix(self.r(), background.r()),
            mix(self.g(), background.g()),
            mix(self.b(), background.b()),
        )
    }

    /// WCAG 2.1 relative luminance (`0.0` black .. `1.0` white).
    #[must_use]
    pub fn relative_luminance(self) -> f64 {
        fn channel(v: u8) -> f64 {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(self.r()) + 0.7152 * channel(self.g()) + 0.0722 * channel(self.b())
    }

    /// WCAG 2.1 contrast ratio (`1.0..=21.0`).
    #[must_use]
    pub fn contrast_ratio(self, other: Self) -> f64 {
        let l1 = self.relative_luminance();
        let l2 = other.relative_luminance();
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }
}

/// Color with an accompanying alpha (`0.0..=1.0`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rgba {
    pub rgb: Rgb,
    pub alpha: f32,
}

impl Rgba {
    #[must_use]
    pub const fn new(rgb: Rgb, alpha: f32) -> Self {
        Self { rgb, alpha }
    }

    #[must_use]
    pub const fn opaque(rgb: Rgb) -> Self {
        Self { rgb, alpha: 1.0 }
    }
}

/// Light or dark desktop color scheme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

/// Built-in fallback Omarchy themes (`docs/configuration.md` §Acceptance checks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinTheme {
    #[default]
    Gruvbox,
    TokyoNight,
    FlexokiLight,
}

impl BuiltinTheme {
    /// Canonical Omarchy theme directory slug.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Gruvbox => "gruvbox",
            Self::TokyoNight => "tokyo-night",
            Self::FlexokiLight => "flexoki-light",
        }
    }

    /// Built-in color mode.
    #[must_use]
    pub const fn mode(self) -> ThemeMode {
        match self {
            Self::Gruvbox | Self::TokyoNight => ThemeMode::Dark,
            Self::FlexokiLight => ThemeMode::Light,
        }
    }

    /// Complete built-in Omarchy palette matching `/usr/share/omarchy/themes/<slug>/colors.toml`.
    #[must_use]
    pub const fn palette(self) -> PaletteColors {
        match self {
            Self::Gruvbox => PaletteColors {
                background: Rgb(0x282828),
                dark_background: Rgb(0x1e1e1e),
                darker_background: Rgb(0x161616),
                lighter_background: Rgb(0x3c3836),
                foreground: Rgb(0xd4be98),
                dark_foreground: Rgb(0x7c6f64),
                light_foreground: Rgb(0xbdae93),
                bright_foreground: Rgb(0xd4be98),
                accent: Rgb(0x7daea3),
                selection: Rgb(0x504945),
                muted: Rgb(0x665c54),
                red: Rgb(0xea6962),
                yellow: Rgb(0xd8a657),
                orange: Rgb(0xe1875c),
                green: Rgb(0xa9b665),
                cyan: Rgb(0x89b482),
                blue: Rgb(0x7daea3),
                magenta: Rgb(0xd3869b),
                brown: Rgb(0x70432e),
            },
            Self::TokyoNight => PaletteColors {
                background: Rgb(0x1a1b26),
                dark_background: Rgb(0x13141c),
                darker_background: Rgb(0x0e0e14),
                lighter_background: Rgb(0x24283b),
                foreground: Rgb(0xa9b1d6),
                dark_foreground: Rgb(0x565f89),
                light_foreground: Rgb(0xb4bee6),
                bright_foreground: Rgb(0xc0caf5),
                accent: Rgb(0x7aa2f7),
                selection: Rgb(0x292e42),
                muted: Rgb(0x414868),
                red: Rgb(0xf7768e),
                yellow: Rgb(0xe0af68),
                orange: Rgb(0xeb927b),
                green: Rgb(0x9ece6a),
                cyan: Rgb(0x449dab),
                blue: Rgb(0x7aa2f7),
                magenta: Rgb(0xad8ee6),
                brown: Rgb(0x75493d),
            },
            Self::FlexokiLight => PaletteColors {
                background: Rgb(0xfffcf0),
                dark_background: Rgb(0xf2efe4),
                darker_background: Rgb(0xe5e2d8),
                lighter_background: Rgb(0xe6e4d9),
                foreground: Rgb(0x100f0f),
                dark_foreground: Rgb(0x878580),
                light_foreground: Rgb(0x403e3c),
                bright_foreground: Rgb(0x100f0f),
                accent: Rgb(0x205ea6),
                selection: Rgb(0xcecdc3),
                muted: Rgb(0xb7b5ac),
                red: Rgb(0xd14d41),
                yellow: Rgb(0xd0a215),
                orange: Rgb(0xd0772b),
                green: Rgb(0x879a39),
                cyan: Rgb(0x3aa99f),
                blue: Rgb(0x205ea6),
                magenta: Rgb(0xce5d97),
                brown: Rgb(0x683b15),
            },
        }
    }

    /// Build a complete [`OmarchyTheme`] from this built-in palette.
    #[must_use]
    pub fn build_theme(self) -> OmarchyTheme {
        let palette = self.palette();
        let mode = self.mode();
        OmarchyTheme::from_parts(
            Some(self.slug().to_owned()),
            None,
            mode,
            palette,
            ControlsTokens::from_palette(&palette),
            SpacingTokens::default(),
            TypographyTokens::default(),
            SurfaceTokens::from_palette(&palette),
            HyprlandAppearance::default(),
            ThemeSource::BuiltinFallback(self),
        )
    }
}

/// Origin of the active [`OmarchyTheme`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeSource {
    OmarchyLive,
    BuiltinFallback(BuiltinTheme),
}

/// Core Omarchy `colors.toml` color slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaletteColors {
    pub background: Rgb,
    pub dark_background: Rgb,
    pub darker_background: Rgb,
    pub lighter_background: Rgb,
    pub foreground: Rgb,
    pub dark_foreground: Rgb,
    pub light_foreground: Rgb,
    pub bright_foreground: Rgb,
    pub accent: Rgb,
    pub selection: Rgb,
    pub muted: Rgb,
    pub red: Rgb,
    pub yellow: Rgb,
    pub orange: Rgb,
    pub green: Rgb,
    pub cyan: Rgb,
    pub blue: Rgb,
    pub magenta: Rgb,
    pub brown: Rgb,
}

impl Default for PaletteColors {
    fn default() -> Self {
        BuiltinTheme::Gruvbox.palette()
    }
}

impl PaletteColors {
    /// Parse an Omarchy `colors.toml` table.
    ///
    /// Requires valid `#RRGGBB` values for `background`, `foreground`, and `accent`.
    /// Optional keys fall back deterministically to the palette or built-in defaults
    /// (`docs/configuration.md` §Configuration model).
    pub fn from_toml_table(table: &Table) -> Result<(ThemeMode, Self), String> {
        let parse_opt = |key: &str| -> Result<Option<Rgb>, String> {
            match table.get(key) {
                None => Ok(None),
                Some(val) => {
                    let s = val
                        .as_str()
                        .ok_or_else(|| format!("palette key `{key}` must be a hex string"))?;
                    Rgb::from_hex(s)
                        .map(Some)
                        .ok_or_else(|| format!("invalid hex color `{s}` for `{key}`"))
                }
            }
        };

        let background = parse_opt("background")?
            .ok_or_else(|| "missing required palette key `background`".to_owned())?;
        let foreground = parse_opt("foreground")?
            .ok_or_else(|| "missing required palette key `foreground`".to_owned())?;
        let accent = parse_opt("accent")?
            .ok_or_else(|| "missing required palette key `accent`".to_owned())?;

        let mode = match table.get("mode").and_then(|v| v.as_str()) {
            Some("light") => ThemeMode::Light,
            Some("dark") => ThemeMode::Dark,
            Some(other) => {
                return Err(format!(
                    "unsupported theme mode `{other}`; expected `dark` or `light`"
                ));
            }
            None => {
                if background.relative_luminance() >= 0.45 {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                }
            }
        };

        let defaults = match mode {
            ThemeMode::Dark => BuiltinTheme::Gruvbox.palette(),
            ThemeMode::Light => BuiltinTheme::FlexokiLight.palette(),
        };

        let dark_background = parse_opt("dark_background")?.unwrap_or(background);
        let darker_background = parse_opt("darker_background")?.unwrap_or(dark_background);
        let lighter_background = parse_opt("lighter_background")?.unwrap_or(background);
        let light_foreground = parse_opt("light_foreground")?.unwrap_or(foreground);
        let bright_foreground = parse_opt("bright_foreground")?.unwrap_or(foreground);
        let muted = parse_opt("muted")?.unwrap_or(accent);
        let dark_foreground = parse_opt("dark_foreground")?.unwrap_or(muted);
        let selection = parse_opt("selection")?.unwrap_or(accent);

        Ok((
            mode,
            Self {
                background,
                dark_background,
                darker_background,
                lighter_background,
                foreground,
                dark_foreground,
                light_foreground,
                bright_foreground,
                accent,
                selection,
                muted,
                red: parse_opt("red")?.unwrap_or(defaults.red),
                yellow: parse_opt("yellow")?.unwrap_or(defaults.yellow),
                orange: parse_opt("orange")?.unwrap_or(defaults.orange),
                green: parse_opt("green")?.unwrap_or(defaults.green),
                cyan: parse_opt("cyan")?.unwrap_or(defaults.cyan),
                blue: parse_opt("blue")?.unwrap_or(accent),
                magenta: parse_opt("magenta")?.unwrap_or(defaults.magenta),
                brown: parse_opt("brown")?.unwrap_or(defaults.brown),
            },
        ))
    }
}

/// Per-side CSS-style border widths in logical pixels (matching Omarchy `shell.toml`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BorderWidth {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
}

impl BorderWidth {
    #[must_use]
    pub const fn uniform(px: f32) -> Self {
        Self {
            top: px,
            right: px,
            bottom: px,
            left: px,
        }
    }

    /// Maximum edge width across all four sides.
    #[must_use]
    pub fn max_side(self) -> f32 {
        self.top.max(self.right).max(self.bottom).max(self.left)
    }

    fn parse_toml_value(val: &toml::Value) -> Option<Self> {
        if let Some(n) = toml_non_negative_f32(val) {
            return Some(Self::uniform(n));
        }
        let s = val.as_str()?;
        let parts: Vec<f32> = s
            .split_whitespace()
            .map(|p| p.parse::<f32>().ok().filter(|n| n.is_finite() && *n >= 0.0))
            .collect::<Option<Vec<_>>>()?;
        match parts.as_slice() {
            [a] => Some(Self::uniform(*a)),
            [y, x] => Some(Self {
                top: *y,
                right: *x,
                bottom: *y,
                left: *x,
            }),
            [t, x, b] => Some(Self {
                top: *t,
                right: *x,
                bottom: *b,
                left: *x,
            }),
            [t, r, b, l] => Some(Self {
                top: *t,
                right: *r,
                bottom: *b,
                left: *l,
            }),
            _ => None,
        }
    }
}

/// Visual tokens for a single Omarchy `[controls]` interactive state.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControlStateStyle {
    pub color: Rgb,
    pub fill_alpha: f32,
    pub border: Rgb,
    pub border_width: BorderWidth,
    pub border_alpha: f32,
}

/// Interactive control state tokens from Omarchy `shell.toml` `[controls]`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControlsTokens {
    pub normal: ControlStateStyle,
    pub hover_cursor: ControlStateStyle,
    pub focus: ControlStateStyle,
    pub selected: ControlStateStyle,
    pub pressed_fill_alpha: f32,
    pub selection_fill_alpha: f32,
}

impl ControlsTokens {
    #[must_use]
    pub const fn from_palette(p: &PaletteColors) -> Self {
        Self {
            normal: ControlStateStyle {
                color: p.foreground,
                fill_alpha: 0.04,
                border: p.foreground,
                border_width: BorderWidth::uniform(1.0),
                border_alpha: 0.4,
            },
            hover_cursor: ControlStateStyle {
                color: p.foreground,
                fill_alpha: 0.08,
                border: p.foreground,
                border_width: BorderWidth::uniform(1.0),
                border_alpha: 0.25,
            },
            focus: ControlStateStyle {
                color: p.foreground,
                fill_alpha: 0.08,
                border: p.accent,
                border_width: BorderWidth::uniform(1.0),
                border_alpha: 0.85,
            },
            selected: ControlStateStyle {
                color: p.foreground,
                fill_alpha: 0.18,
                border: p.accent,
                border_width: BorderWidth::uniform(0.0),
                border_alpha: 1.0,
            },
            pressed_fill_alpha: 0.22,
            selection_fill_alpha: 0.35,
        }
    }

    fn apply_table(&mut self, table: &Table, hypr: &HyprlandBorderTokens) {
        apply_control_state(&mut self.normal, table, "normal", hypr);
        apply_control_state(&mut self.hover_cursor, table, "hover-cursor", hypr);
        apply_control_state(&mut self.focus, table, "focus", hypr);
        apply_control_state(&mut self.selected, table, "selected", hypr);
        if let Some(a) = table.get("pressed-fill-alpha").and_then(toml_unit_alpha) {
            self.pressed_fill_alpha = a;
        }
        if let Some(a) = table.get("selection-fill-alpha").and_then(toml_unit_alpha) {
            self.selection_fill_alpha = a;
        }
    }
}

fn apply_control_state(
    state: &mut ControlStateStyle,
    table: &Table,
    prefix: &str,
    hypr: &HyprlandBorderTokens,
) {
    if let Some(c) = table
        .get(&format!("{prefix}-color"))
        .and_then(|v| resolve_shell_color(v, hypr))
    {
        state.color = c;
    }
    if let Some(a) = table
        .get(&format!("{prefix}-fill-alpha"))
        .and_then(toml_unit_alpha)
    {
        state.fill_alpha = a;
    }
    if let Some(c) = table
        .get(&format!("{prefix}-border"))
        .and_then(|v| resolve_shell_color(v, hypr))
    {
        state.border = c;
    }
    if let Some(bw) = table
        .get(&format!("{prefix}-border-width"))
        .and_then(BorderWidth::parse_toml_value)
    {
        state.border_width = bw;
    }
    if let Some(v) = table
        .get(&format!("{prefix}-border-width-top"))
        .and_then(toml_non_negative_f32)
    {
        state.border_width.top = v;
    }
    if let Some(v) = table
        .get(&format!("{prefix}-border-width-right"))
        .and_then(toml_non_negative_f32)
    {
        state.border_width.right = v;
    }
    if let Some(v) = table
        .get(&format!("{prefix}-border-width-bottom"))
        .and_then(toml_non_negative_f32)
    {
        state.border_width.bottom = v;
    }
    if let Some(v) = table
        .get(&format!("{prefix}-border-width-left"))
        .and_then(toml_non_negative_f32)
    {
        state.border_width.left = v;
    }
    if let Some(a) = table
        .get(&format!("{prefix}-border-alpha"))
        .and_then(toml_unit_alpha)
    {
        state.border_alpha = a;
    }
}

/// Shared spacing scale and optional per-token pixel pins from `[spacing]`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpacingTokens {
    pub scale: f32,
    pub scale_with_font: bool,
    pub xxs: Option<f32>,
    pub xs: Option<f32>,
    pub sm: Option<f32>,
    pub md: Option<f32>,
    pub lg: Option<f32>,
    pub xl: Option<f32>,
    pub xxl: Option<f32>,
    pub control_gap: Option<f32>,
    pub control_padding_x: Option<f32>,
    pub control_padding_y: Option<f32>,
    pub control_height: Option<f32>,
    pub row_gap: Option<f32>,
    pub row_padding_x: Option<f32>,
    pub panel_padding: Option<f32>,
    pub popup_padding: Option<f32>,
}

impl Default for SpacingTokens {
    fn default() -> Self {
        Self {
            scale: 1.0,
            scale_with_font: true,
            xxs: None,
            xs: None,
            sm: None,
            md: None,
            lg: None,
            xl: None,
            xxl: None,
            control_gap: None,
            control_padding_x: None,
            control_padding_y: None,
            control_height: None,
            row_gap: None,
            row_padding_x: None,
            panel_padding: None,
            popup_padding: None,
        }
    }
}

impl SpacingTokens {
    /// Compute the effective scale multiplier for a given font `base_size`.
    #[must_use]
    pub fn effective_multiplier(&self, font_base_size: f32) -> f32 {
        let font_factor = if self.scale_with_font {
            (font_base_size / 12.0).max(0.5)
        } else {
            1.0
        };
        self.scale * font_factor
    }

    /// Resolve a spacing token in logical pixels, honoring explicit per-token pins.
    #[must_use]
    pub fn resolve_px(
        &self,
        pinned: Option<f32>,
        default_at_12px: f32,
        font_base_size: f32,
    ) -> f32 {
        pinned.unwrap_or_else(|| {
            (default_at_12px * self.effective_multiplier(font_base_size)).round()
        })
    }

    /// Effective `md` spacing token (`6 px` at `scale = 1.0`, `base_size = 12`).
    #[must_use]
    pub fn md_px(&self, font_base_size: f32) -> f32 {
        self.resolve_px(self.md, 6.0, font_base_size)
    }

    /// Effective `lg` spacing token (`8 px` at `scale = 1.0`, `base_size = 12`).
    #[must_use]
    pub fn lg_px(&self, font_base_size: f32) -> f32 {
        self.resolve_px(self.lg, 8.0, font_base_size)
    }

    /// Effective control height (`28 px` at `scale = 1.0`, `base_size = 12`).
    #[must_use]
    pub fn control_height_px(&self, font_base_size: f32) -> f32 {
        self.resolve_px(self.control_height, 28.0, font_base_size)
    }

    /// Effective popup padding (`14 px` at `scale = 1.0`, `base_size = 12`).
    #[must_use]
    pub fn popup_padding_px(&self, font_base_size: f32) -> f32 {
        self.resolve_px(self.popup_padding, 14.0, font_base_size)
    }

    fn apply_table(&mut self, table: &Table) {
        if let Some(scale) = table.get("scale").and_then(toml_positive_f32) {
            self.scale = scale;
        }
        if let Some(flag) = table.get("scale-with-font").and_then(toml::Value::as_bool) {
            self.scale_with_font = flag;
        }
        let pins: &mut [(&str, &mut Option<f32>)] = &mut [
            ("xxs", &mut self.xxs),
            ("xs", &mut self.xs),
            ("sm", &mut self.sm),
            ("md", &mut self.md),
            ("lg", &mut self.lg),
            ("xl", &mut self.xl),
            ("xxl", &mut self.xxl),
            ("control-gap", &mut self.control_gap),
            ("control-padding-x", &mut self.control_padding_x),
            ("control-padding-y", &mut self.control_padding_y),
            ("control-height", &mut self.control_height),
            ("row-gap", &mut self.row_gap),
            ("row-padding-x", &mut self.row_padding_x),
            ("panel-padding", &mut self.panel_padding),
            ("popup-padding", &mut self.popup_padding),
        ];
        for (key, slot) in pins {
            if let Some(px) = table.get(*key).and_then(toml_non_negative_f32) {
                **slot = Some(px);
            }
        }
    }
}

/// Font families resolved via fontconfig plus Omarchy `[font]` typographic scale.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TypographyTokens {
    /// Monospace font family for origins, shortcuts, identities, and grants.
    pub mono_family: String,
    /// System UI sans-serif family for page titles and descriptive prose.
    pub ui_family: String,
    /// Root size in logical pixels (`[font] base-size`, default `12.0`).
    pub base_size: f32,
    pub caption: Option<f32>,
    pub body_small: Option<f32>,
    pub body: Option<f32>,
    pub subtitle: Option<f32>,
    pub title: Option<f32>,
    pub heading: Option<f32>,
    pub icon: Option<f32>,
}

impl Default for TypographyTokens {
    fn default() -> Self {
        Self {
            mono_family: "monospace".to_owned(),
            ui_family: "sans-serif".to_owned(),
            base_size: 12.0,
            caption: None,
            body_small: None,
            body: None,
            subtitle: None,
            title: None,
            heading: None,
            icon: None,
        }
    }
}

impl TypographyTokens {
    /// Effective body size (`base_size` unless explicitly pinned).
    #[must_use]
    pub fn body_px(&self) -> f32 {
        self.body.unwrap_or(self.base_size)
    }

    /// Effective caption size (`base_size * 10/12` unless pinned).
    #[must_use]
    pub fn caption_px(&self) -> f32 {
        self.caption
            .unwrap_or_else(|| (self.base_size * (10.0 / 12.0)).max(1.0).round())
    }

    /// Effective subtitle size (`base_size * 13/12` unless pinned).
    #[must_use]
    pub fn subtitle_px(&self) -> f32 {
        self.subtitle
            .unwrap_or_else(|| (self.base_size * (13.0 / 12.0)).round())
    }

    /// Effective heading size (`base_size * 16/12` unless pinned).
    #[must_use]
    pub fn heading_px(&self) -> f32 {
        self.heading
            .unwrap_or_else(|| (self.base_size * (16.0 / 12.0)).round())
    }

    fn apply_table(&mut self, table: &Table) {
        if let Some(size) = table.get("base-size").and_then(toml_positive_f32)
            && size >= 1.0
        {
            self.base_size = size;
        }
        let pins: &mut [(&str, &mut Option<f32>)] = &mut [
            ("caption", &mut self.caption),
            ("body-small", &mut self.body_small),
            ("body", &mut self.body),
            ("subtitle", &mut self.subtitle),
            ("title", &mut self.title),
            ("heading", &mut self.heading),
            ("icon", &mut self.icon),
        ];
        for (key, slot) in pins {
            if let Some(px) = table.get(*key).and_then(toml_positive_f32) {
                **slot = Some(px);
            }
        }
    }
}

/// Shared Hyprland border color tokens from `[hyprland]` in `shell.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyprlandBorderTokens {
    pub active_border: Rgb,
    pub active_border_foreground: Rgb,
}

impl HyprlandBorderTokens {
    #[must_use]
    pub const fn from_palette(p: &PaletteColors) -> Self {
        Self {
            active_border: p.accent,
            active_border_foreground: p.foreground,
        }
    }
}

/// Surface appearance for popups, menus, notifications, and bar chrome from `shell.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceTokens {
    pub hyprland_borders: HyprlandBorderTokens,
    pub bar_background: Rgba,
    pub bar_text: Rgb,
    pub bar_active: Rgb,
    pub popup_background: Rgba,
    pub popup_text: Rgb,
    pub popup_border: Rgba,
    pub popup_border_width: BorderWidth,
    pub menu_background: Rgba,
    pub menu_text: Rgb,
    pub menu_border: Rgba,
    pub menu_scrim: Rgba,
    pub menu_selected_background: Rgba,
    pub menu_selected_text: Rgb,
    pub notification_background: Rgba,
    pub notification_text: Rgb,
    pub notification_border: Rgba,
}

impl SurfaceTokens {
    #[must_use]
    pub const fn from_palette(p: &PaletteColors) -> Self {
        let hypr = HyprlandBorderTokens::from_palette(p);
        Self {
            hyprland_borders: hypr,
            bar_background: Rgba::opaque(p.background),
            bar_text: p.foreground,
            bar_active: p.red,
            popup_background: Rgba::opaque(p.background),
            popup_text: p.foreground,
            popup_border: Rgba::opaque(hypr.active_border),
            popup_border_width: BorderWidth::uniform(1.0),
            menu_background: Rgba::opaque(p.background),
            menu_text: p.foreground,
            menu_border: Rgba::opaque(hypr.active_border_foreground),
            menu_scrim: Rgba::new(p.background, 0.5),
            menu_selected_background: Rgba::new(p.foreground, 0.08),
            menu_selected_text: p.accent,
            notification_background: Rgba::opaque(p.background),
            notification_text: p.foreground,
            notification_border: Rgba::opaque(hypr.active_border),
        }
    }

    fn apply_shell_root(&mut self, root: &Table) {
        if let Some(hypr_tbl) = root.get("hyprland").and_then(toml::Value::as_table) {
            if let Some(c) = hypr_tbl
                .get("active-border")
                .and_then(|v| v.as_str())
                .and_then(Rgb::parse_omarchy_color)
            {
                self.hyprland_borders.active_border = c;
            }
            if let Some(c) = hypr_tbl
                .get("active-border-foreground")
                .and_then(|v| v.as_str())
                .and_then(Rgb::parse_omarchy_color)
            {
                self.hyprland_borders.active_border_foreground = c;
            }
        }
        let hypr = self.hyprland_borders;

        if let Some(bar) = root.get("bar").and_then(toml::Value::as_table) {
            apply_rgba(
                &mut self.bar_background,
                bar,
                "background",
                "background-alpha",
                &hypr,
            );
            if let Some(c) = bar.get("text").and_then(|v| resolve_shell_color(v, &hypr)) {
                self.bar_text = c;
            }
            if let Some(c) = bar
                .get("active")
                .and_then(|v| resolve_shell_color(v, &hypr))
            {
                self.bar_active = c;
            }
        }
        if let Some(popups) = root.get("popups").and_then(toml::Value::as_table) {
            apply_rgba(
                &mut self.popup_background,
                popups,
                "background",
                "background-alpha",
                &hypr,
            );
            if let Some(c) = popups
                .get("text")
                .and_then(|v| resolve_shell_color(v, &hypr))
            {
                self.popup_text = c;
            }
            apply_rgba(
                &mut self.popup_border,
                popups,
                "border",
                "border-alpha",
                &hypr,
            );
            if let Some(bw) = popups
                .get("border-width")
                .and_then(BorderWidth::parse_toml_value)
            {
                self.popup_border_width = bw;
            }
        }
        if let Some(menu) = root.get("menu").and_then(toml::Value::as_table) {
            apply_rgba(
                &mut self.menu_background,
                menu,
                "background",
                "background-alpha",
                &hypr,
            );
            if let Some(c) = menu.get("text").and_then(|v| resolve_shell_color(v, &hypr)) {
                self.menu_text = c;
            }
            apply_rgba(&mut self.menu_border, menu, "border", "border-alpha", &hypr);
            apply_rgba(&mut self.menu_scrim, menu, "scrim", "scrim-alpha", &hypr);
            apply_rgba(
                &mut self.menu_selected_background,
                menu,
                "selected-background",
                "selected-background-alpha",
                &hypr,
            );
            if let Some(c) = menu
                .get("selected-text")
                .and_then(|v| resolve_shell_color(v, &hypr))
            {
                self.menu_selected_text = c;
            }
        }
        if let Some(notif) = root.get("notifications").and_then(toml::Value::as_table) {
            apply_rgba(
                &mut self.notification_background,
                notif,
                "background",
                "background-alpha",
                &hypr,
            );
            if let Some(c) = notif
                .get("text")
                .and_then(|v| resolve_shell_color(v, &hypr))
            {
                self.notification_text = c;
            }
            apply_rgba(
                &mut self.notification_border,
                notif,
                "border",
                "border-alpha",
                &hypr,
            );
        }
    }
}

fn apply_rgba(
    target: &mut Rgba,
    table: &Table,
    color_key: &str,
    alpha_key: &str,
    hypr: &HyprlandBorderTokens,
) {
    if let Some(c) = table
        .get(color_key)
        .and_then(|v| resolve_shell_color(v, hypr))
    {
        target.rgb = c;
    }
    if let Some(a) = table.get(alpha_key).and_then(toml_unit_alpha) {
        target.alpha = a;
    }
}

/// Hyprland compositor decoration tokens affecting browser chrome geometry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyprlandAppearance {
    /// Window/control rounding in logical pixels (`decoration:rounding`).
    pub rounding: u32,
    /// Border thickness in logical pixels (`general:border_size`).
    pub border_size: u32,
}

/// Supervision state category for color + shape + text redundancy (`BWB-1535`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisionRole {
    /// External CLI client actively reading or operating (`▸`).
    Working,
    /// Pending approval or private hand-off waiting on the human (`⏸`).
    Waiting,
    /// Disconnected or errored session requiring attention (`●`).
    Problem,
    /// Human owner took over a supervised tab (`You`).
    HumanControl,
}

/// Color + shape + text cue for a supervision state (never color alone).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisionCue {
    pub role: SupervisionRole,
    pub glyph: &'static str,
    pub short_label: &'static str,
    pub label: &'static str,
    pub foreground: Rgb,
    pub background: Rgb,
    pub border: Rgb,
}

/// Page transport/origin security classification (`docs/plan.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecurityLevel {
    /// Verified HTTPS connection.
    Secure,
    /// Local browser-owned page (`omasium://...`), never displaying a network lock.
    Internal,
    /// Plain HTTP or broken TLS — rendered conspicuously with shape + text + warning tint.
    Insecure,
    /// Transport or certificate error.
    Error,
}

/// Color + shape + text cue for site security indicators.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecurityCue {
    pub level: SecurityLevel,
    pub glyph: &'static str,
    pub label: &'static str,
    pub show_network_lock: bool,
    pub foreground: Rgb,
    pub background: Rgb,
    pub border: Rgb,
}

/// Redundant shape + border + color cue for active rail rows, focus rings, and popups.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StructuralCue {
    pub background: Rgb,
    pub foreground: Rgb,
    pub border_color: Rgb,
    pub border_width: f32,
    pub edge_stripe_width: f32,
    pub edge_stripe_color: Rgb,
    pub corner_radius: f32,
}

/// Semantic UI palette derived from Omarchy palette, `shell.toml`, and Hyprland rounding
/// (`BWB-1535`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticPalette {
    pub window_bg: Rgb,
    pub rail_bg: Rgb,
    pub topbar_bg: Rgb,
    pub field_bg: Rgb,
    pub elevated_bg: Rgb,
    pub popup_bg: Rgb,
    pub popup_border: Rgb,
    pub popup_border_width: f32,
    pub scrim: Rgba,
    pub divider: Rgb,

    pub text_primary: Rgb,
    pub text_secondary: Rgb,
    pub text_muted: Rgb,
    pub text_on_accent: Rgb,

    pub accent: Rgb,
    pub active_row_bg: Rgb,
    pub active_row_edge: Rgb,
    pub active_row_fg: Rgb,
    pub hover_row_bg: Rgb,
    pub focus_ring: Rgb,
    pub focus_ring_width: f32,

    pub insecure_warning_fg: Rgb,
    pub insecure_warning_bg: Rgb,
    pub insecure_warning_border: Rgb,
    pub error_fg: Rgb,
    pub error_bg: Rgb,
    pub success_fg: Rgb,
    pub caution_fg: Rgb,
    pub caution_bg: Rgb,

    pub working_fg: Rgb,
    pub working_bg: Rgb,
    pub waiting_fg: Rgb,
    pub waiting_bg: Rgb,
    pub problem_fg: Rgb,
    pub problem_bg: Rgb,
    pub human_control_fg: Rgb,
    pub human_control_bg: Rgb,

    pub corner_radius: f32,
}

impl SemanticPalette {
    /// Derive semantic UI roles from parsed Omarchy inputs.
    #[must_use]
    pub fn derive(
        mode: ThemeMode,
        p: &PaletteColors,
        controls: &ControlsTokens,
        surfaces: &SurfaceTokens,
        hyprland: &HyprlandAppearance,
    ) -> Self {
        let wash = |color: Rgb, alpha: f32| color.blend_over(p.background, alpha);
        let text_on_accent = if p.accent.contrast_ratio(p.darker_background)
            >= p.accent.contrast_ratio(p.bright_foreground)
        {
            p.darker_background
        } else {
            p.bright_foreground
        };
        let divider_alpha = match mode {
            ThemeMode::Dark => 0.35,
            ThemeMode::Light => 0.45,
        };
        let active_row_bg = controls
            .selected
            .color
            .blend_over(p.background, controls.selected.fill_alpha.max(0.12));
        let hover_row_bg = controls
            .hover_cursor
            .color
            .blend_over(p.background, controls.hover_cursor.fill_alpha.max(0.06));
        let focus_ring = if controls.focus.border.contrast_ratio(p.background) >= 2.5 {
            controls.focus.border
        } else {
            p.accent
        };

        Self {
            window_bg: p.background,
            rail_bg: p.background,
            topbar_bg: p.dark_background,
            field_bg: p.dark_background,
            elevated_bg: p.lighter_background,
            popup_bg: surfaces.popup_background.rgb,
            popup_border: surfaces.popup_border.rgb,
            popup_border_width: surfaces.popup_border_width.max_side().max(1.0),
            scrim: surfaces.menu_scrim,
            divider: p.muted.blend_over(p.background, divider_alpha),

            text_primary: p.foreground,
            text_secondary: p.light_foreground,
            text_muted: p.dark_foreground,
            text_on_accent,

            accent: p.accent,
            active_row_bg,
            active_row_edge: p.accent,
            active_row_fg: p.bright_foreground,
            hover_row_bg,
            focus_ring,
            focus_ring_width: controls.focus.border_width.max_side().max(2.0),

            insecure_warning_fg: p.red,
            insecure_warning_bg: wash(p.red, 0.14),
            insecure_warning_border: p.red,
            error_fg: p.red,
            error_bg: wash(p.red, 0.14),
            success_fg: p.green,
            caution_fg: p.yellow,
            caution_bg: wash(p.yellow, 0.14),

            working_fg: p.green,
            working_bg: wash(p.green, 0.14),
            waiting_fg: p.yellow,
            waiting_bg: wash(p.yellow, 0.14),
            problem_fg: p.red,
            problem_bg: wash(p.red, 0.14),
            human_control_fg: p.accent,
            human_control_bg: wash(p.accent, 0.14),

            corner_radius: hyprland.rounding as f32,
        }
    }

    /// Return the color + shape + text cue for a supervision state (`BWB-1535`).
    #[must_use]
    pub fn supervision_cue(&self, role: SupervisionRole) -> SupervisionCue {
        match role {
            SupervisionRole::Working => SupervisionCue {
                role,
                glyph: "▸",
                short_label: "working",
                label: "Working",
                foreground: self.working_fg,
                background: self.working_bg,
                border: self.working_fg,
            },
            SupervisionRole::Waiting => SupervisionCue {
                role,
                glyph: "⏸",
                short_label: "waiting",
                label: "Waiting",
                foreground: self.waiting_fg,
                background: self.waiting_bg,
                border: self.waiting_fg,
            },
            SupervisionRole::Problem => SupervisionCue {
                role,
                glyph: "●",
                short_label: "problem",
                label: "Problem",
                foreground: self.problem_fg,
                background: self.problem_bg,
                border: self.problem_fg,
            },
            SupervisionRole::HumanControl => SupervisionCue {
                role,
                glyph: "◈",
                short_label: "You",
                label: "Human control",
                foreground: self.human_control_fg,
                background: self.human_control_bg,
                border: self.human_control_fg,
            },
        }
    }

    /// Return the color + shape + text cue for a page security indicator.
    #[must_use]
    pub fn security_cue(&self, level: SecurityLevel) -> SecurityCue {
        match level {
            SecurityLevel::Secure => SecurityCue {
                level,
                glyph: "🔒",
                label: "Secure",
                show_network_lock: true,
                foreground: self.text_secondary,
                background: self.field_bg,
                border: self.divider,
            },
            SecurityLevel::Internal => SecurityCue {
                level,
                glyph: "⌂",
                label: "Internal",
                show_network_lock: false,
                foreground: self.text_muted,
                background: self.field_bg,
                border: self.divider,
            },
            SecurityLevel::Insecure => SecurityCue {
                level,
                glyph: "⚠",
                label: "Not secure",
                show_network_lock: false,
                foreground: self.insecure_warning_fg,
                background: self.insecure_warning_bg,
                border: self.insecure_warning_border,
            },
            SecurityLevel::Error => SecurityCue {
                level,
                glyph: "✕",
                label: "Connection error",
                show_network_lock: false,
                foreground: self.error_fg,
                background: self.error_bg,
                border: self.error_fg,
            },
        }
    }

    /// Return redundant active-row styling (accent edge stripe + fill + primary ink).
    #[must_use]
    pub fn active_row_cue(&self) -> StructuralCue {
        StructuralCue {
            background: self.active_row_bg,
            foreground: self.active_row_fg,
            border_color: self.active_row_edge,
            border_width: 0.0,
            edge_stripe_width: 2.0,
            edge_stripe_color: self.active_row_edge,
            corner_radius: self.corner_radius.min(6.0),
        }
    }

    /// Return redundant keyboard focus-ring styling (guaranteed visible ring width >= 2 px).
    #[must_use]
    pub fn focus_ring_cue(&self) -> StructuralCue {
        StructuralCue {
            background: self.hover_row_bg,
            foreground: self.text_primary,
            border_color: self.focus_ring,
            border_width: self.focus_ring_width.max(2.0),
            edge_stripe_width: 0.0,
            edge_stripe_color: self.focus_ring,
            corner_radius: self.corner_radius.min(6.0),
        }
    }

    /// Return popup/flyout surface styling with explicit active border and rounding.
    #[must_use]
    pub fn popup_cue(&self) -> StructuralCue {
        StructuralCue {
            background: self.popup_bg,
            foreground: self.text_primary,
            border_color: self.popup_border,
            border_width: self.popup_border_width.max(1.0),
            edge_stripe_width: 0.0,
            edge_stripe_color: self.popup_border,
            corner_radius: self.corner_radius,
        }
    }
}

/// Complete validated Omarchy desktop appearance snapshot consumed by Omasium chrome.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OmarchyTheme {
    pub theme_name: Option<String>,
    pub generation: Option<String>,
    pub mode: ThemeMode,
    pub palette: PaletteColors,
    pub controls: ControlsTokens,
    pub spacing: SpacingTokens,
    pub typography: TypographyTokens,
    pub surfaces: SurfaceTokens,
    pub hyprland: HyprlandAppearance,
    pub semantic: SemanticPalette,
    pub source: ThemeSource,
    /// Browser chrome appearance changes never force page reloads or mutate page CSS.
    pub site_colors_independent: bool,
}

impl Default for OmarchyTheme {
    fn default() -> Self {
        BuiltinTheme::Gruvbox.build_theme()
    }
}

impl OmarchyTheme {
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn from_parts(
        theme_name: Option<String>,
        generation: Option<String>,
        mode: ThemeMode,
        palette: PaletteColors,
        controls: ControlsTokens,
        spacing: SpacingTokens,
        typography: TypographyTokens,
        surfaces: SurfaceTokens,
        hyprland: HyprlandAppearance,
        source: ThemeSource,
    ) -> Self {
        let semantic = SemanticPalette::derive(mode, &palette, &controls, &surfaces, &hyprland);
        Self {
            theme_name,
            generation,
            mode,
            palette,
            controls,
            spacing,
            typography,
            surfaces,
            hyprland,
            semantic,
            source,
            site_colors_independent: true,
        }
    }

    /// Preferred `prefers-color-scheme` hint offered to web engines without forcing page CSS.
    #[must_use]
    pub const fn preferred_color_scheme(&self) -> ThemeMode {
        self.mode
    }
}

/// Resolves fontconfig aliases (`monospace`, `sans-serif`) into concrete font family names.
pub trait FontResolver: Send + Sync {
    fn resolve_family(&self, alias: &str) -> Option<String>;
}

/// Production font resolver delegating to `fc-match`.
#[derive(Clone, Copy, Debug, Default)]
pub struct FontconfigResolver;

impl FontResolver for FontconfigResolver {
    fn resolve_family(&self, alias: &str) -> Option<String> {
        let output = Command::new("fc-match")
            .args(["-f", "%{family[0]}", alias])
            .output()
            .ok()?;
        if !output.status.success() || output.stdout.is_empty() {
            return None;
        }
        let resolved = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if resolved.is_empty() {
            None
        } else {
            Some(resolved)
        }
    }
}

/// Deterministic font resolver for headless tests and non-fontconfig environments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticFontResolver {
    pub mono: String,
    pub ui: String,
}

impl Default for StaticFontResolver {
    fn default() -> Self {
        Self {
            mono: "JetBrainsMono Nerd Font".to_owned(),
            ui: "Inter".to_owned(),
        }
    }
}

impl FontResolver for StaticFontResolver {
    fn resolve_family(&self, alias: &str) -> Option<String> {
        match alias {
            "monospace" => Some(self.mono.clone()),
            "sans-serif" => Some(self.ui.clone()),
            _ => None,
        }
    }
}

/// Supplies live Hyprland appearance tokens (such as `decoration:rounding`) to the theme adapter.
pub trait RoundingProvider: Send + Sync {
    fn query_appearance(&self) -> Option<HyprlandAppearance>;
}

/// Static Hyprland appearance provider for tests or headless sessions.
#[derive(Clone, Copy, Debug, Default)]
pub struct StaticRoundingProvider(pub HyprlandAppearance);

impl RoundingProvider for StaticRoundingProvider {
    fn query_appearance(&self) -> Option<HyprlandAppearance> {
        Some(self.0)
    }
}

/// Filesystem locations inspected by [`AppearanceAdapter`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppearancePaths {
    /// Active Omarchy state dir (normally `~/.local/state/omarchy/current`).
    pub current_dir: PathBuf,
    /// User Omarchy config dir (normally `~/.config/omarchy`), holding optional `shell.toml`.
    pub user_config_dir: PathBuf,
    /// Optional fontconfig config dir (normally `~/.config/fontconfig`).
    pub fontconfig_dir: Option<PathBuf>,
}

impl AppearancePaths {
    /// Discover standard XDG Omarchy theme and config directories without creating files.
    #[must_use]
    pub fn discover() -> Option<Self> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())?;
        let xdg = |var: &str, rel: &str| {
            env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(rel))
        };
        let state = xdg("XDG_STATE_HOME", ".local/state");
        let config = xdg("XDG_CONFIG_HOME", ".config");
        Some(Self {
            current_dir: state.join("omarchy/current"),
            user_config_dir: config.join("omarchy"),
            fontconfig_dir: Some(config.join("fontconfig")),
        })
    }

    /// Construct explicit paths (useful for fixture tests and isolated XDG environments).
    #[must_use]
    pub fn new(
        current_dir: PathBuf,
        user_config_dir: PathBuf,
        fontconfig_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            current_dir,
            user_config_dir,
            fontconfig_dir,
        }
    }

    /// Path to `current/theme`.
    #[must_use]
    pub fn active_theme_dir(&self) -> PathBuf {
        self.current_dir.join("theme")
    }

    /// Path to `current/theme/colors.toml`.
    #[must_use]
    pub fn colors_toml(&self) -> PathBuf {
        self.active_theme_dir().join("colors.toml")
    }

    /// Path to `current/theme/shell.toml`.
    #[must_use]
    pub fn theme_shell_toml(&self) -> PathBuf {
        self.active_theme_dir().join("shell.toml")
    }

    /// Path to user override `~/.config/omarchy/shell.toml`.
    #[must_use]
    pub fn user_shell_toml(&self) -> PathBuf {
        self.user_config_dir.join("shell.toml")
    }

    /// Path to `current/theme.generation`.
    #[must_use]
    pub fn generation_file(&self) -> PathBuf {
        self.current_dir.join("theme.generation")
    }

    /// Path to `current/theme.name`.
    #[must_use]
    pub fn theme_name_file(&self) -> PathBuf {
        self.current_dir.join("theme.name")
    }
}

/// Outcome of attempting to reload the active Omarchy theme from disk.
#[derive(Clone, Debug, PartialEq)]
pub enum AppearanceReloadResult {
    /// A new validated [`OmarchyTheme`] replaced the previous snapshot.
    Updated(OmarchyTheme),
    /// Reload succeeded and matched the existing snapshot byte-for-byte.
    Unchanged(OmarchyTheme),
    /// Theme directory/files were temporarily missing or malformed; retained last valid snapshot.
    RetainedLastValid { reason: String, theme: OmarchyTheme },
}

impl AppearanceReloadResult {
    /// Return the active [`OmarchyTheme`] after this reload attempt.
    #[must_use]
    pub fn theme(&self) -> &OmarchyTheme {
        match self {
            Self::Updated(t) | Self::Unchanged(t) | Self::RetainedLastValid { theme: t, .. } => t,
        }
    }
}

/// Active watcher handle returned by [`AppearanceAdapter::watch`].
///
/// Dropping this handle stops the underlying filesystem watcher cleanly.
pub struct AppearanceWatchHandle {
    _watcher: Option<RecommendedWatcher>,
    receiver: async_channel::Receiver<OmarchyTheme>,
    watched_paths: Vec<PathBuf>,
}

impl AppearanceWatchHandle {
    /// Receiver producing validated [`OmarchyTheme`] snapshots whenever the desktop theme changes.
    #[must_use]
    pub fn updates(&self) -> &async_channel::Receiver<OmarchyTheme> {
        &self.receiver
    }

    /// Directories currently monitored by `notify`.
    #[must_use]
    pub fn watched_paths(&self) -> &[PathBuf] {
        &self.watched_paths
    }
}

/// Stateful live Omarchy theme loader and file watcher (`BWB-1534`–`BWB-1536`).
pub struct AppearanceAdapter {
    paths: AppearancePaths,
    font_resolver: Arc<dyn FontResolver>,
    rounding_provider: Option<Arc<dyn RoundingProvider>>,
    last_valid: Arc<RwLock<OmarchyTheme>>,
}

impl AppearanceAdapter {
    /// Create an adapter initialized with the built-in fallback (default: Gruvbox),
    /// then immediately attempt an initial live read from `paths`.
    #[must_use]
    pub fn new(
        paths: AppearancePaths,
        fallback: BuiltinTheme,
        font_resolver: Arc<dyn FontResolver>,
        rounding_provider: Option<Arc<dyn RoundingProvider>>,
    ) -> Self {
        let initial = fallback.build_theme();
        let adapter = Self {
            paths,
            font_resolver,
            rounding_provider,
            last_valid: Arc::new(RwLock::new(initial)),
        };
        let _ = adapter.reload_now();
        adapter
    }

    /// Construct an adapter using system XDG paths and `fc-match`.
    /// Falls back cleanly to Gruvbox if XDG paths cannot be discovered.
    #[must_use]
    pub fn discover_system(rounding_provider: Option<Arc<dyn RoundingProvider>>) -> Self {
        let paths = AppearancePaths::discover().unwrap_or_else(|| {
            AppearancePaths::new(
                PathBuf::from("/nonexistent/omarchy/current"),
                PathBuf::from("/nonexistent/omarchy"),
                None,
            )
        });
        Self::new(
            paths,
            BuiltinTheme::Gruvbox,
            Arc::new(FontconfigResolver),
            rounding_provider,
        )
    }

    /// Return the current validated [`OmarchyTheme`] snapshot.
    #[must_use]
    pub fn current(&self) -> OmarchyTheme {
        self.last_valid.read().clone()
    }

    /// Return the configured filesystem paths.
    #[must_use]
    pub fn paths(&self) -> &AppearancePaths {
        &self.paths
    }

    /// Re-read Omarchy theme files, user overrides, fonts, and Hyprland rounding.
    ///
    /// Never panics or clobbers the last valid theme when files are temporarily missing
    /// (mid-swap) or syntactically malformed.
    pub fn reload_now(&self) -> AppearanceReloadResult {
        match load_theme_from_disk(
            &self.paths,
            self.font_resolver.as_ref(),
            self.rounding_provider.as_deref(),
        ) {
            Ok(candidate) => {
                let mut guard = self.last_valid.write();
                if *guard == candidate {
                    AppearanceReloadResult::Unchanged(guard.clone())
                } else {
                    *guard = candidate.clone();
                    AppearanceReloadResult::Updated(candidate)
                }
            }
            Err(err) => {
                let retained = self.last_valid.read().clone();
                AppearanceReloadResult::RetainedLastValid {
                    reason: err.to_string(),
                    theme: retained,
                }
            }
        }
    }

    /// Start watching Omarchy's theme directory, generation file, user `shell.toml`,
    /// and fontconfig directory via `notify`.
    ///
    /// Gracefully returns a quiet handle when the Omarchy state directory does not
    /// exist on non-Omarchy systems.
    pub fn watch(&self) -> Result<AppearanceWatchHandle, OmarchyError> {
        let (tx, rx) = async_channel::bounded::<OmarchyTheme>(8);
        let paths = self.paths.clone();
        let font_resolver = Arc::clone(&self.font_resolver);
        let rounding_provider = self.rounding_provider.clone();
        let last_valid = Arc::clone(&self.last_valid);

        let mut watched_paths = Vec::new();
        let watch_targets = collect_watch_targets(&self.paths);
        if watch_targets.is_empty() {
            return Ok(AppearanceWatchHandle {
                _watcher: None,
                receiver: rx,
                watched_paths,
            });
        }

        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let Ok(event) = result else {
                return;
            };
            if event.kind.is_access() {
                return;
            }
            if !event.paths.iter().any(|p| is_relevant_theme_path(p)) {
                return;
            }
            if let Ok(candidate) =
                load_theme_from_disk(&paths, font_resolver.as_ref(), rounding_provider.as_deref())
            {
                let mut guard = last_valid.write();
                if *guard != candidate {
                    *guard = candidate.clone();
                    let _ = tx.try_send(candidate);
                }
            }
        })
        .map_err(|e| OmarchyError::ThemeWatch(e.to_string()))?;

        for (dir, mode) in watch_targets {
            watcher
                .watch(&dir, mode)
                .map_err(|e| OmarchyError::ThemeWatch(format!("{}: {e}", dir.display())))?;
            watched_paths.push(dir);
        }

        Ok(AppearanceWatchHandle {
            _watcher: Some(watcher),
            receiver: rx,
            watched_paths,
        })
    }
}

/// Pure function loading and merging a single Omarchy theme snapshot from disk.
pub fn load_theme_from_disk(
    paths: &AppearancePaths,
    font_resolver: &dyn FontResolver,
    rounding_provider: Option<&dyn RoundingProvider>,
) -> Result<OmarchyTheme, OmarchyError> {
    let colors_path = paths.colors_toml();
    let colors_raw =
        fs::read_to_string(&colors_path).map_err(|source| OmarchyError::ThemeRead {
            path: colors_path.clone(),
            source,
        })?;
    let colors_table: Table =
        toml::from_str(&colors_raw).map_err(|err| OmarchyError::ThemeParse {
            path: colors_path.clone(),
            message: err.to_string(),
        })?;
    let (mode, palette) = PaletteColors::from_toml_table(&colors_table).map_err(|message| {
        OmarchyError::ThemeParse {
            path: colors_path,
            message,
        }
    })?;

    let mut controls = ControlsTokens::from_palette(&palette);
    let mut spacing = SpacingTokens::default();
    let mut typography = TypographyTokens::default();
    let mut surfaces = SurfaceTokens::from_palette(&palette);

    if let Some(mono) = font_resolver.resolve_family("monospace") {
        typography.mono_family = mono;
    }
    if let Some(ui) = font_resolver.resolve_family("sans-serif") {
        typography.ui_family = ui;
    }

    // Merge theme/shell.toml first, then ~/.config/omarchy/shell.toml user overrides.
    for shell_path in [paths.theme_shell_toml(), paths.user_shell_toml()] {
        match fs::read_to_string(&shell_path) {
            Ok(content) => {
                let shell_table: Table =
                    toml::from_str(&content).map_err(|err| OmarchyError::ThemeParse {
                        path: shell_path.clone(),
                        message: err.to_string(),
                    })?;
                apply_shell_toml(
                    &shell_table,
                    &mut controls,
                    &mut spacing,
                    &mut typography,
                    &mut surfaces,
                );
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(source) => {
                return Err(OmarchyError::ThemeRead {
                    path: shell_path,
                    source,
                });
            }
        }
    }

    let hyprland = rounding_provider
        .and_then(RoundingProvider::query_appearance)
        .unwrap_or_default();

    let generation = read_optional_trimmed(&paths.generation_file());
    let theme_name = read_optional_trimmed(&paths.theme_name_file());

    Ok(OmarchyTheme::from_parts(
        theme_name,
        generation,
        mode,
        palette,
        controls,
        spacing,
        typography,
        surfaces,
        hyprland,
        ThemeSource::OmarchyLive,
    ))
}

/// Apply one parsed Omarchy `shell.toml` table onto existing theme tokens.
pub fn apply_shell_toml(
    shell: &Table,
    controls: &mut ControlsTokens,
    spacing: &mut SpacingTokens,
    typography: &mut TypographyTokens,
    surfaces: &mut SurfaceTokens,
) {
    surfaces.apply_shell_root(shell);
    if let Some(ctrl_tbl) = shell.get("controls").and_then(toml::Value::as_table) {
        controls.apply_table(ctrl_tbl, &surfaces.hyprland_borders);
    }
    if let Some(spacing_tbl) = shell.get("spacing").and_then(toml::Value::as_table) {
        spacing.apply_table(spacing_tbl);
    }
    if let Some(font_tbl) = shell.get("font").and_then(toml::Value::as_table) {
        typography.apply_table(font_tbl);
    }
}

fn resolve_shell_color(val: &toml::Value, hypr: &HyprlandBorderTokens) -> Option<Rgb> {
    let raw = val.as_str()?.trim();
    match raw {
        "hyprland.active-border" => Some(hypr.active_border),
        "hyprland.active-border-foreground" => Some(hypr.active_border_foreground),
        _ => Rgb::parse_omarchy_color(raw),
    }
}

fn toml_f32(val: &toml::Value) -> Option<f32> {
    let n = val
        .as_float()
        .or_else(|| val.as_integer().map(|i| i as f64))? as f32;
    n.is_finite().then_some(n)
}

fn toml_positive_f32(val: &toml::Value) -> Option<f32> {
    toml_f32(val).filter(|n| *n > 0.0)
}

fn toml_non_negative_f32(val: &toml::Value) -> Option<f32> {
    toml_f32(val).filter(|n| *n >= 0.0)
}

fn toml_unit_alpha(val: &toml::Value) -> Option<f32> {
    toml_f32(val).filter(|n| (0.0..=1.0).contains(n))
}

fn read_optional_trimmed(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn collect_watch_targets(paths: &AppearancePaths) -> Vec<(PathBuf, RecursiveMode)> {
    let mut targets = Vec::new();
    if paths.current_dir.is_dir() {
        targets.push((paths.current_dir.clone(), RecursiveMode::Recursive));
    }
    if paths.user_config_dir.is_dir() {
        targets.push((paths.user_config_dir.clone(), RecursiveMode::NonRecursive));
    }
    if let Some(fc) = &paths.fontconfig_dir
        && fc.is_dir()
    {
        targets.push((fc.clone(), RecursiveMode::NonRecursive));
    }
    targets
}

/// Returns true if a filesystem change path may affect Omarchy appearance.
#[must_use]
pub fn is_relevant_theme_path(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some(
            "theme"
                | "theme.generation"
                | "theme.name"
                | "colors.toml"
                | "shell.toml"
                | "fonts.conf"
                | "hyprland.lua"
        )
    )
}
