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
        for (name, value) in [
            ("bg", p.background),
            ("surface", p.surface),
            ("fg", p.foreground),
            ("muted", p.muted),
            ("link", p.accent),
            ("visited", p.visited),
            ("border", p.border),
            ("selection", p.selection),
            ("selection-fg", p.selection_text),
            ("danger", p.danger),
        ] {
            css.push_str(&format!("--omasium-{name}:#{:06x};", value & 0xffffff));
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
