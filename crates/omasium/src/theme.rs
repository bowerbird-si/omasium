//! Read the active Omarchy palette without modifying desktop configuration.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gpui::{App, AppContext, Global, SharedString, rgb};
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
}

impl Global for Theme {}

impl Default for Theme {
    // Gruvbox is also the fallback outside Omarchy.
    fn default() -> Self {
        Self {
            background: 0x282828,
            field: 0x1e1e1e,
            foreground: 0xd4be98,
            secondary: 0xbdae93,
            border: 0x665c54,
            accent: 0x7daea3,
            selection: 0x504945,
            sun: 0xd8a657,
            font: "monospace".into(),
            size: 12.,
        }
    }
}

impl Theme {
    fn from_palette(palette: &Table) -> Option<Self> {
        let color = |key| {
            let hex = palette.get(key)?.as_str()?.strip_prefix('#')?;
            if hex.len() != 6 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()
        };
        let background = color("background")?;
        let foreground = color("foreground")?;
        let accent = color("accent")?;
        Some(Self {
            background,
            foreground,
            accent,
            field: color("dark_background").unwrap_or(background),
            secondary: color("light_foreground").unwrap_or(foreground),
            border: color("muted").unwrap_or(accent),
            selection: color("selection").unwrap_or(accent),
            sun: color("yellow").unwrap_or(accent),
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
        colors.muted_foreground = rgb(self.secondary).into();
        cx.set_global(self);
        cx.refresh_windows();
    }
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
        if let Ok(output) = Command::new("fc-match")
            .args(["-f", "%{family[0]}", "monospace"])
            .output()
            && output.status.success()
            && !output.stdout.is_empty()
        {
            theme.font = String::from_utf8_lossy(&output.stdout).into_owned().into();
        }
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
        Some("theme" | "theme.generation" | "colors.toml" | "shell.toml" | "fonts.conf")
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
}
