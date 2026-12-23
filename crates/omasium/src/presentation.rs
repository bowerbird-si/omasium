//! Per-document presentation choices. Navigation and history stay with CEF.
use crate::shell::host_protocol::{HostCommand, PageAdapter, PageStyle};
use crate::shell::reader_view::{PendingSnapshotIntent, ReaderSource};
use crate::theme::rgb_luminance;
use crate::{Shell, Theme};
use gpui::{App, Context, Window};
use omasium_config::ReaderFontFamily;
use omasium_engine::ViewId;
use omasium_extract::{AdapterKind, Confidence, ExtractResult};
use std::collections::BTreeMap;
use std::time::Duration;
use url::Url;

#[derive(Default)]
pub(crate) struct Presentation {
    pub styler: Option<bool>,
    pub reader_decided: bool,
    styled: bool,
    font: Option<ReaderFontFamily>,
}

#[derive(Default)]
pub(crate) struct Presentations {
    pub pages: BTreeMap<ViewId, Presentation>,
    pub private: BTreeMap<String, [Option<bool>; 2]>,
}

fn adapter(url: &Url) -> PageAdapter {
    use PageAdapter::*;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Generic;
    }
    if let Some(page) = omasium_extract::news::news_page(url) {
        return match page {
            omasium_extract::news::NewsPage::Article => NewsArticle,
            omasium_extract::news::NewsPage::Front => NewsFront,
        };
    }
    let host = url.host_str().unwrap_or_default();
    if let Some(lang) = host.strip_suffix(".wikipedia.org") {
        let lang = lang.strip_suffix(".m").unwrap_or(lang);
        if !matches!(lang, "www" | "m" | "meta")
            && !lang.is_empty()
            && lang.bytes().all(|c| c.is_ascii_lowercase() || c == b'-')
            && url.path().strip_prefix("/wiki/").is_some_and(|s| {
                !s.is_empty() && !s.contains(':') && !s.to_ascii_lowercase().contains("%3a")
            })
            && url.query().is_none()
        {
            return Wikipedia;
        }
    }
    if host == "news.ycombinator.com" {
        let mut item = false;
        for (k, v) in url.query_pairs() {
            if v.parse::<u64>().ok().is_none_or(|n| n == 0) {
                return Generic;
            }
            match k.as_ref() {
                "id" if !item && url.path() == "/item" => item = true,
                "p" => (),
                _ => return Generic,
            }
        }
        if item
            || matches!(
                url.path(),
                "/" | "/news" | "/newest" | "/best" | "/ask" | "/show"
            )
        {
            return HackerNews;
        }
    }
    Generic
}

pub(crate) fn suitable(url: &str, result: &ExtractResult) -> bool {
    let report = &result.report;
    if report.confidence == Confidence::Low
        || report.word_count == 0
        || result.document.blocks.is_empty()
    {
        return false;
    }
    match Url::parse(url).ok().as_ref().map(adapter) {
        Some(PageAdapter::Wikipedia) => report.adapter == AdapterKind::Wikipedia,
        Some(PageAdapter::HackerNews) => report.adapter == AdapterKind::HackerNews,
        Some(PageAdapter::NewsFront) => false,
        Some(PageAdapter::NewsArticle) => {
            report.adapter == AdapterKind::Article
                && report.word_count >= 80
                && result
                    .document
                    .blocks
                    .iter()
                    .filter(|b| matches!(b, omasium_extract::Block::Paragraph(_)))
                    .take(2)
                    .count()
                    == 2
        }
        Some(PageAdapter::Generic) => report.word_count >= 40,
        None => false,
    }
}

fn contrast(a: u32, b: u32) -> f32 {
    let (a, b) = (rgb_luminance(a) + 0.05, rgb_luminance(b) + 0.05);
    a.max(b) / a.min(b)
}

fn palette(t: &Theme) -> PageStyle {
    let bg = t.background;
    let fallback = if contrast(bg, 0) > contrast(bg, 0xffffff) {
        0
    } else {
        0xffffff
    };
    let fg = if contrast(t.foreground, bg) >= 4.5 {
        t.foreground
    } else {
        fallback
    };
    let raised = Theme::mix_rgb(bg, fg, if t.is_dark() { 0.055 } else { 0.04 });
    let surface = if contrast(fg, raised) >= 4.5 {
        raised
    } else {
        bg
    };
    // Keep the hue of weak accents where possible, including on light palettes.
    let text = |c| {
        (0..=20)
            .map(|step| Theme::mix_rgb(c, fg, step as f32 / 20.))
            .find(|color| contrast(*color, bg) >= 4.5 && contrast(*color, surface) >= 4.5)
            .unwrap_or(fg)
    };
    PageStyle {
        adapter: PageAdapter::Generic,
        family: ReaderFontFamily::Sans,
        sans: t.font_sans.to_string(),
        serif: t.font_serif.to_string(),
        mono: t.font_mono.to_string(),
        dark: t.is_dark(),
        background: bg,
        surface,
        foreground: fg,
        muted: text(Theme::mix_rgb(t.secondary, bg, 0.17)),
        accent: text(t.accent),
        visited: text(t.ansi[5]),
        border: t.border,
        selection: t.selection,
        selection_text: if contrast(fg, t.selection) >= 4.5 {
            fg
        } else if contrast(0, t.selection) > contrast(0xffffff, t.selection) {
            0
        } else {
            0xffffff
        },
        danger: text(t.danger),
    }
}

impl Shell {
    pub(crate) fn site_choices(&self, host: &str, private: bool) -> [Option<bool>; 2] {
        if private && let Some(p) = self.presentation.private.get(host) {
            return *p;
        }
        let site = self.config_manager.config().sites.get(host);
        [
            site.and_then(|s| s.reader.as_ref()?.auto),
            site.and_then(|s| s.styler.as_ref()?.auto),
        ]
    }

    fn page_policy(&self, vid: ViewId) -> Option<(PageAdapter, bool, bool)> {
        let tab = self.controller.tab_by_view(vid)?;
        let url = Url::parse(&tab.current_url).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let a = adapter(&url);
        let tuned = a != PageAdapter::Generic;
        let [reader, styler] = self.site_choices(url.host_str()?, tab.is_private);
        let cfg = self.config_manager.config();
        Some((
            a,
            a != PageAdapter::NewsFront && reader.unwrap_or(tuned && cfg.reader.auto_tuned),
            styler.unwrap_or(tuned && cfg.styler.auto_tuned),
        ))
    }

    pub(crate) fn cycle_site_choice(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.controller.active_tab() else {
            return;
        };
        let Ok(url) = Url::parse(&tab.current_url) else {
            return;
        };
        let Some(host) = url.host_str() else { return };
        let mut choices = self.site_choices(host, tab.is_private);
        let value = match choices[index] {
            None => Some(true),
            Some(true) => Some(false),
            Some(false) => None,
        };
        if tab.is_private {
            choices[index] = value;
            self.presentation.private.insert(host.into(), choices);
            self.sync_page_styles(cx);
            cx.notify();
        } else {
            let field = format!("sites.{host}.{}.auto", ["reader", "styler"][index]);
            if self.config_manager.active().source_of(&field).is_lua() {
                self.show_toast(format!("{field} is managed by config.lua"), window, cx);
                return;
            }
            if let Some(b) = value {
                self.set_settings_bool(&field, b, window, cx);
            } else {
                self.clear_settings_ui_override(&field, window, cx);
            }
        }
    }

    pub(crate) fn active_styler_font(&self) -> Option<ReaderFontFamily> {
        let page = self
            .presentation
            .pages
            .get(&self.controller.active_view_id()?)?;
        page.styled.then(|| {
            page.font
                .unwrap_or(self.config_manager.config().styler.font_family)
        })
    }

    pub(crate) fn cycle_typeface(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_active_tab_in_reader() {
            self.toggle_reader_font_family(cx);
        } else if let Some(vid) = self.controller.active_view_id()
            && let Some(family) = self.active_styler_font()
        {
            self.presentation.pages.entry(vid).or_default().font = Some(family.next());
            self.sync_page_style(vid, cx);
            cx.notify();
        } else {
            self.show_toast("Enable Styler or Reader to change the typeface", window, cx);
        }
    }

    pub(crate) fn toggle_styler(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(vid) = self
            .controller
            .active_view_id()
            .filter(|v| self.page_policy(*v).is_some())
        else {
            self.show_toast("Styler needs a live website", window, cx);
            return;
        };
        let page = self.presentation.pages.entry(vid).or_default();
        page.styler = Some(!page.styled);
        self.sync_page_style(vid, cx);
        cx.notify();
    }

    pub(crate) fn sync_page_styles(&mut self, cx: &App) {
        for v in self.presentation.pages.keys().copied().collect::<Vec<_>>() {
            self.sync_page_style(v, cx);
        }
    }

    fn sync_page_style(&mut self, vid: ViewId, cx: &App) {
        let Some((adapter, _, default)) = self.page_policy(vid) else {
            return;
        };
        let Some(view) = self.views.get(&vid) else {
            return;
        };
        let document = view.document_id();
        let state = self.presentation.pages.entry(vid).or_default();
        let enabled = state.styler.unwrap_or(default);
        if !enabled && !state.styled {
            return;
        }
        state.styled = enabled;
        let style = enabled.then(|| PageStyle {
            adapter,
            family: state
                .font
                .unwrap_or(self.config_manager.config().styler.font_family),
            ..palette(cx.global::<Theme>())
        });
        self.send_host_command(HostCommand::SetPageStyle {
            view_id: vid.raw(),
            document,
            style,
        });
    }

    pub(crate) fn clear_presentation(&mut self, vid: ViewId, window: &mut Window) {
        self.presentation.pages.remove(&vid);
        self.pending_reader_nav_timeouts.remove(&vid);
        if let Some(tab) = self.controller.tab_by_view(vid)
            && self
                .reader_tabs
                .get(&tab.id)
                .is_some_and(|r| matches!(r.source, ReaderSource::LiveHtml { .. }))
            && let Some(old) = self.reader_tabs.remove(&tab.id)
        {
            if let Some(id) = old.pending_request_id {
                self.reader_snapshot_timeouts.remove(&id);
            }
            if old.cef_hidden && self.controller.is_view_visible(vid) {
                self.set_cef_view_hidden_for_reader(vid, false, window);
            }
        }
    }

    pub(crate) fn reset_presentation(
        &mut self,
        vid: ViewId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // SPA transitions keep the previous document's sheet until it is replaced or removed.
        let styled = self.presentation.pages.get(&vid).is_some_and(|p| p.styled);
        self.clear_presentation(vid, window);
        if self.page_policy(vid).is_none() {
            return;
        }
        self.presentation.pages.insert(
            vid,
            Presentation {
                styled,
                ..Default::default()
            },
        );
        self.sync_page_style(vid, cx);
        if self.auto_reader_allowed(vid) {
            let task = cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(2500))
                    .await;
                let _ = this.update_in(cx, |shell, window, cx| shell.page_ready(vid, window, cx));
            });
            self.pending_reader_nav_timeouts.insert(vid, task);
        }
    }

    pub(crate) fn page_ready(&mut self, vid: ViewId, window: &mut Window, cx: &mut Context<Self>) {
        self.pending_reader_nav_timeouts.remove(&vid);
        let Some(page) = self.presentation.pages.get_mut(&vid) else {
            return;
        };
        if page.reader_decided {
            return;
        }
        page.reader_decided = true;
        // A commit can arrive before the main world exists.
        if page.styled {
            self.sync_page_style(vid, cx);
        }
        if !self.auto_reader_allowed(vid) {
            return;
        }
        let Some(tab) = self.controller.tab_by_view(vid) else {
            return;
        };
        let Some(host) = &self.host else { return };
        let id = self.reader_snapshots.begin_request(
            vid,
            tab.current_url.clone(),
            PendingSnapshotIntent::Automatic { tab_id: tab.id },
        );
        host.extract_dom_snapshot(vid, id);
        self.schedule_dom_snapshot_timeout(id, Some(window), cx);
    }

    pub(crate) fn auto_reader_allowed(&self, vid: ViewId) -> bool {
        self.page_policy(vid).is_some_and(|(_, r, _)| r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium_extract::{ExtractOptions, extract_html};

    #[test]
    fn news_routes_distinguish_articles_from_fronts_and_interactive_pages() {
        for raw in [
            "www.vrt.be/vrtnws/nl/2026/12/17/nieuws/?utm_source=test",
            "tijd.be/ondernemen/energie/verhaal/10512345.html",
            "www.lecho.be/economie/entreprises/rapport/10512345.html",
            "www.hln.be/binnenland/bericht~aa11bb22/",
            "demorgen.be/nieuws/bericht~bb0f3f8d/",
            "nos.nl/artikel/2644694-titel",
            "www.nu.nl/buitenland/6420175/bericht.html",
            "tweakers.net/nieuws/255834/artikel.html",
            "www.theguardian.com/world/2026/dec/19/story",
            "www.bbc.com/news/articles/ck1wrwzzd1vxo",
        ] {
            let url = Url::parse(&format!("https://{raw}")).unwrap();
            assert_eq!(adapter(&url), PageAdapter::NewsArticle, "{raw}");
        }
        for raw in [
            "https://www.vrt.be/vrtnws/nl/",
            "https://www.vrt.be/vrtnws/nl/net-binnen/",
            "https://www.vrt.be/vrtnws/nl/regio/",
            "https://www.vrt.be/vrtnws/nl/rubrieken/binnenland/",
            "https://www.vrt.be/vrtnws/nl/dossiers/2026/07/natuurbranden/",
            "https://www.tijd.be/",
            "https://www.bbc.co.uk/news",
        ] {
            assert_eq!(adapter(&Url::parse(raw).unwrap()), PageAdapter::NewsFront);
        }
        for raw in [
            "https://www.vrt.be/vrtnws/nl/kijk/2026/12/19/video/",
            "https://www.tijd.be/login",
            "https://tijd.be.evil.example/a/b/10512345.html",
            "https://www.hln.be/sport/live-match~aa11bb22/",
            "https://www.theguardian.com/world/live/2026/dec/19/story",
            "https://nos.nl/liveblog/2644694-titel",
        ] {
            assert_eq!(adapter(&Url::parse(raw).unwrap()), PageAdapter::Generic);
        }
    }

    #[test]
    fn news_reader_requires_sustained_prose() {
        let url = "https://www.vrt.be/vrtnws/nl/2026/12/17/nieuws/";
        let options = ExtractOptions {
            base_url: Some(url.into()),
            ..Default::default()
        };
        let result = extract_html(
            include_str!("../../omasium-extract/tests/fixtures/vrt_nws_article.html"),
            &options,
        )
        .unwrap();
        assert!(suitable(url, &result));
        assert!(!suitable("https://www.vrt.be/vrtnws/nl/", &result));
        let teaser = extract_html(
            "<article><h1>Voor abonnees</h1><p>Lees verder met een abonnement.</p></article>",
            &options,
        )
        .unwrap();
        assert!(!suitable(url, &teaser));
    }

    #[test]
    fn only_tuned_read_routes_opt_in() {
        for (raw, expected) in [
            (
                "https://en.wikipedia.org/wiki/Rust#History",
                PageAdapter::Wikipedia,
            ),
            (
                "https://nl.m.wikipedia.org/wiki/Gent",
                PageAdapter::Wikipedia,
            ),
            (
                "https://news.ycombinator.com/news?p=2",
                PageAdapter::HackerNews,
            ),
            (
                "https://news.ycombinator.com/item?id=23",
                PageAdapter::HackerNews,
            ),
            ("https://news.ycombinator.com/", PageAdapter::HackerNews),
            (
                "https://en.wikipedia.org/wiki/Special%3ALogin",
                PageAdapter::Generic,
            ),
            (
                "https://en.wikipedia.org/wiki/Rust?action=edit",
                PageAdapter::Generic,
            ),
            (
                "https://en.wikipedia.org.evil.example/wiki/Rust",
                PageAdapter::Generic,
            ),
            (
                "https://news.ycombinator.com/item?id=bad",
                PageAdapter::Generic,
            ),
            (
                "https://news.ycombinator.com/vote?id=23",
                PageAdapter::Generic,
            ),
            ("http://news.ycombinator.com/news", PageAdapter::Generic),
        ] {
            assert_eq!(adapter(&Url::parse(raw).unwrap()), expected, "{raw}");
        }
    }

    #[test]
    fn auto_reader_requires_content_and_the_matching_adapter() {
        let wiki = "https://en.wikipedia.org/wiki/Rust";
        let hn = "https://news.ycombinator.com/";
        for (url, html) in [
            (
                wiki,
                include_str!("../../omasium-extract/tests/fixtures/wikipedia_vector2022_rust.html"),
            ),
            (
                hn,
                include_str!("../../omasium-extract/tests/fixtures/hackernews_list.html"),
            ),
            (
                "https://news.ycombinator.com/item?id=42",
                include_str!("../../omasium-extract/tests/fixtures/hackernews_thread.html"),
            ),
            (
                "https://example.org/article",
                include_str!("../../omasium-extract/tests/fixtures/medium_article.html"),
            ),
        ] {
            let mut r = extract_html(
                html,
                &ExtractOptions {
                    base_url: Some(url.into()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(suitable(url, &r), "{url}: {:?}", r.report);
            assert!(!suitable(if url == wiki { hn } else { wiki }, &r));
            r.report.confidence = Confidence::Low;
            assert!(!suitable(url, &r));
        }
    }

    #[test]
    fn palettes_keep_text_legible_and_track_accent_changes() {
        for bg in [0x111111, 0xeeeeee, 0x777777] {
            let mut theme = Theme {
                background: bg,
                foreground: bg,
                field: bg,
                accent: bg,
                selection: bg,
                ..Default::default()
            };
            let p = palette(&theme);
            for color in [p.foreground, p.muted, p.accent, p.visited, p.danger] {
                assert!(contrast(color, bg) >= 4.5 && contrast(color, p.surface) >= 4.5);
            }
            assert!(contrast(p.selection, p.selection_text) >= 4.5);
            if bg == 0x111111 {
                theme.accent = 0x44ff88;
                assert_ne!(p, palette(&theme));
            }
        }
    }
}
