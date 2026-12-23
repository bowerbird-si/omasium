//! The chrome's colours, from the live Omarchy theme.
use omasium_omarchy::{OmarchyTheme, Rgb, ThemeMode};
use rune::Color;

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// Behind everything: the rail and the gutter around the page.
    pub ground: Color,
    /// Resting fill of controls on the ground.
    pub well: Color,
    /// Floating panels.
    pub panel: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub danger: Color,
    pub hairline: Color,
    pub shadow: Color,
    /// The page's own blank colour, so a new tab doesn't flash white.
    pub page: Color,
    pub page_rgb: u32,
    /// Monogram tiles for sites without an icon.
    pub tiles: [Color; 6],
}

pub fn color(rgb: Rgb) -> Color {
    rune::hex(&format!("#{:06x}", rgb.to_u32())).unwrap_or(Color::BLACK)
}

/// WCAG relative luminance.
fn luminance(rgb: Rgb) -> f32 {
    let channel = |shift: u32| {
        let c = ((rgb.to_u32() >> shift) & 0xff) as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

fn contrast(a: Rgb, b: Rgb) -> f32 {
    let (a, b) = (luminance(a) + 0.05, luminance(b) + 0.05);
    a.max(b) / a.min(b)
}

fn blend(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let mix = |shift: u32| {
        let (x, y) = ((a.to_u32() >> shift) & 0xff, (b.to_u32() >> shift) & 0xff);
        ((x as f32 + (y as f32 - x as f32) * t).round() as u32) << shift
    };
    Rgb(mix(16) | mix(8) | mix(0))
}

/// `text` faded towards `ground` as far as `fade`, but never below `floor`:1 contrast. Themes vary
/// too much for a fixed fade to stay readable.
fn faded(text: Rgb, ground: Rgb, fade: f32, floor: f32) -> Rgb {
    (0..=10)
        .map(|step| blend(text, ground, fade * (1.0 - step as f32 / 10.0)))
        .find(|&c| contrast(c, ground) >= floor)
        .unwrap_or(text)
}

impl Palette {
    pub fn new(theme: &OmarchyTheme) -> Self {
        let p = &theme.palette;
        let dark = theme.mode == ThemeMode::Dark;
        let (bg, fg) = (p.background, p.foreground);
        let ground = blend(
            bg,
            if dark { Rgb(0) } else { fg },
            if dark { 0.18 } else { 0.05 },
        );
        let on_accent = [bg, fg, Rgb(0xffffff), Rgb(0x000000)]
            .into_iter()
            .find(|&c| contrast(c, p.accent) >= 4.5)
            .unwrap_or(if luminance(p.accent) > 0.18 {
                Rgb(0)
            } else {
                Rgb(0xffffff)
            });
        Self {
            dark,
            ground: color(ground),
            well: color(fg).alpha(if dark { 0.055 } else { 0.10 }),
            panel: color(blend(bg, fg, if dark { 0.06 } else { 0.0 })),
            text: color(faded(fg, ground, 0.0, 7.0)),
            dim: color(faded(fg, ground, 0.38, 4.5)),
            faint: color(faded(fg, ground, 0.55, 3.0)),
            accent: color(p.accent),
            on_accent: color(on_accent),
            danger: color(p.red),
            hairline: color(fg).alpha(if dark { 0.07 } else { 0.14 }),
            shadow: Color::BLACK.alpha(if dark { 0.42 } else { 0.16 }),
            page: color(bg),
            page_rgb: bg.to_u32(),
            tiles: [p.blue, p.magenta, p.green, p.orange, p.cyan, p.red].map(color),
        }
    }

    /// A steady tile colour per host.
    pub fn tile(&self, host: &str) -> Color {
        let hash = host
            .bytes()
            .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b.into()));
        self.tiles[hash as usize % self.tiles.len()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dim_text_stays_readable_on_every_builtin_like_theme() {
        // The theme's own text misses the floor here, so it must not fade at all.
        let (fg, bg) = (Rgb(0x7c6f64), Rgb(0xfbf1c7));
        assert!(contrast(fg, bg) < 4.5);
        assert_eq!(faded(fg, bg, 0.38, 4.5).to_u32(), fg.to_u32());
        let (fg, bg) = (Rgb(0xebdbb2), Rgb(0x282828));
        let dim = faded(fg, bg, 0.38, 4.5);
        assert!(contrast(dim, bg) >= 4.5 && contrast(dim, bg) < contrast(fg, bg));
    }
}
