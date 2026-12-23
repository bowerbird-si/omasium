//! One constructed stylesheet per main document. Replacing <head> leaves it intact.
use super::host_protocol::{PageAdapter, PageStyle};

// Escape a Fontconfig family as one CSS string, even when it contains punctuation.
fn font_stack(name: &str, generic: &str) -> String {
    if name.is_empty() || name == generic {
        return generic.into();
    }
    let escaped: String = name
        .chars()
        .map(|ch| format!("\\{:x} ", ch as u32))
        .collect();
    format!("'{escaped}', {generic}")
}

fn mix_rgb(a: u32, b: u32, t: f32) -> u32 {
    let blend = |shift: u32| -> u32 {
        let ca = ((a >> shift) & 0xff) as f32;
        let cb = ((b >> shift) & 0xff) as f32;
        (ca + (cb - ca) * t).round().clamp(0.0, 255.0) as u32
    };
    (blend(16) << 16) | (blend(8) << 8) | blend(0)
}

fn rel_luminance(rgb: u32) -> f32 {
    let lin = |shift: u32| -> f32 {
        let c = ((rgb >> shift) & 0xff) as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(16) + 0.7152 * lin(8) + 0.0722 * lin(0)
}

fn contrasting_ink(bg: u32) -> u32 {
    let l = rel_luminance(bg);
    let vs_black = (l + 0.05) / 0.05;
    let vs_white = 1.05 / (l + 0.05);
    if vs_black >= vs_white {
        0x111111
    } else {
        0xffffff
    }
}

/// Format an `0xRRGGBB` color as a CSS Color 4 space-separated HSL triplet
/// (`H S% L%`) for sites using `hsl(var(--token) / alpha)` design tokens.
fn rgb_to_hsl_triplet(rgb: u32) -> String {
    let r = ((rgb >> 16) & 0xff) as f32 / 255.0;
    let g = ((rgb >> 8) & 0xff) as f32 / 255.0;
    let b = (rgb & 0xff) as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let l = (max + min) * 0.5;
    let s = if d == 0.0 {
        0.0
    } else {
        d / (1.0 - (2.0 * l - 1.0).abs())
    };
    let h = if d == 0.0 {
        0.0
    } else if (max - r).abs() < f32::EPSILON {
        60.0 * (((g - b) / d).rem_euclid(6.0))
    } else if (max - g).abs() < f32::EPSILON {
        60.0 * (((b - r) / d) + 2.0)
    } else {
        60.0 * (((r - g) / d) + 4.0)
    };
    format!("{h:.1} {:.1}% {:.1}%", s * 100.0, l * 100.0)
}

pub(super) fn script(style: Option<&PageStyle>) -> String {
    let css = style.map(|p| {
        let adapter = match p.adapter {
            PageAdapter::Generic => "",
            PageAdapter::NewsArticle | PageAdapter::NewsFront => include_str!("styler-news.css"),
            PageAdapter::Wikipedia => include_str!("styler-wikipedia.css"),
            PageAdapter::HackerNews => include_str!("styler-hn.css"),
        };
        let mut css = format!(
            "@media screen and (forced-colors: none) {{ :root {{ color-scheme: {} !important;",
            if p.dark { "dark" } else { "light" }
        );
        let surface_high = mix_rgb(
            p.background,
            p.foreground,
            if p.dark { 0.12 } else { 0.08 },
        );
        let on_link = contrasting_ink(p.accent);
        for (name, value) in [
            ("bg", p.background),
            ("surface", p.surface),
            ("surface-high", surface_high),
            ("fg", p.foreground),
            ("muted", p.muted),
            ("link", p.accent),
            ("on-link", on_link),
            ("visited", p.visited),
            ("border", p.border),
            ("selection", p.selection),
            ("selection-fg", p.selection_text),
            ("danger", p.danger),
        ] {
            css.push_str(&format!("--omasium-{name}:#{:06x};", value & 0xffffff));
        }
        for (name, value) in [
            ("bg", p.background),
            ("surface", p.surface),
            ("surface-high", surface_high),
            ("fg", p.foreground),
            ("muted", p.muted),
            ("link", p.accent),
            ("on-link", on_link),
            ("border", p.border),
            ("danger", p.danger),
        ] {
            css.push_str(&format!(
                "--omasium-{name}-hsl:{};",
                rgb_to_hsl_triplet(value)
            ));
        }
        let prose = p.family.key();
        if p.adapter == PageAdapter::Wikipedia {
            css.push_str(if p.family == omasium_config::ReaderFontFamily::Mono {
                "--omasium-wiki-heading:1.55rem;"
            } else {
                "--omasium-wiki-heading:1.85rem;"
            });
        }
        for (token, name, generic) in [
            ("mono", &p.mono, "monospace"),
            ("sans", &p.sans, "sans-serif"),
            ("serif", &p.serif, "serif"),
        ] {
            css.push_str(&format!("--omasium-{token}:{};", font_stack(name, generic)));
        }
        css.push_str(&format!(
            "--omasium-prose:var(--omasium-{prose});--omasium-invert:{};",
            u8::from(p.dark)
        ));
        css.push('}');
        css.push_str(include_str!("styler-tokens.css"));
        let news = matches!(p.adapter, PageAdapter::NewsArticle | PageAdapter::NewsFront);
        if news {
            // Keep the publisher's branding, login and payment surfaces outside the article theme.
            css.push_str("html,body{background-color:var(--omasium-bg)!important} @scope (main,article,.articleColumn,.articleContent,[itemprop=articleBody]) to (dialog,[role=dialog],[aria-modal=true],[class*=paywall i],[class*=modal i],[class*=overlay i],#didomi-host) {");
        }
        css.push_str(include_str!("styler.css"));
        if news { css.push('}'); }
        css.push_str(adapter);
        css.push('}');
        css
    });
    include_str!("styler.js").replace("__CSS__", &serde_json::to_string(&css).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_names_are_escaped_as_one_family() {
        let stack = font_stack("München's Mono;}", "monospace");
        assert!(!stack.contains([';', '}']));
        assert!(stack.ends_with("', monospace"));
        assert_eq!(font_stack("sans-serif", "sans-serif"), "sans-serif");
    }

    #[test]
    fn hsl_triplets_and_contrasting_ink_format_cleanly() {
        assert_eq!(rgb_to_hsl_triplet(0x000000), "0.0 0.0% 0.0%");
        assert_eq!(rgb_to_hsl_triplet(0xffffff), "0.0 0.0% 100.0%");
        assert_eq!(rgb_to_hsl_triplet(0xff0000), "0.0 100.0% 50.0%");
        assert_eq!(contrasting_ink(0xebdbb2), 0x111111);
        assert_eq!(contrasting_ink(0x1d00ff), 0xffffff);
    }

    #[test]
    fn only_the_requested_site_rules_are_included() {
        for adapter in [
            PageAdapter::Generic,
            PageAdapter::NewsArticle,
            PageAdapter::NewsFront,
            PageAdapter::Wikipedia,
            PageAdapter::HackerNews,
        ] {
            let js = script(Some(&PageStyle {
                family: omasium_config::ReaderFontFamily::Mono,
                mono: "JetBrains Mono".into(),
                sans: "Sans".into(),
                serif: "Serif".into(),
                adapter,
                dark: true,
                background: 0xff123456,
                surface: 0,
                foreground: 0xffffff,
                muted: 0,
                accent: 0,
                visited: 0,
                border: 0,
                selection: 0,
                selection_text: 0,
                danger: 0,
            }));
            assert!(js.contains("--omasium-prose:var(--omasium-mono)"));
            assert!(js.contains("--omasium-bg:#123456;"));
            assert!(js.contains("forced-colors: none"));
            assert_eq!(
                js.contains(".mw-parser-output"),
                adapter == PageAdapter::Wikipedia
            );
            assert_eq!(js.contains("#hnmain"), adapter == PageAdapter::HackerNews);
            assert_eq!(
                js.contains(".articleColumn"),
                matches!(adapter, PageAdapter::NewsArticle | PageAdapter::NewsFront)
            );
            assert!(!js.contains("__CSS__"));
        }
        assert!(script(None).contains("const css = null;"));
    }
}
