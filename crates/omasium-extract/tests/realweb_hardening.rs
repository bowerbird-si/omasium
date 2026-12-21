//! Real-world extraction hardening tests (`BWB-1577`, `BWB-1579`, `docs/reader.md`):
//! - Wikipedia Vector 2022 adapter (chrome strip, immediate lead, infobox, math, figures, tables)
//! - Modern Next.js / SPA web-app resilience (`nomad.watch`-class)
//! - `data-omasium-hidden="1"`, absolute/protocol-relative/fragment URL resolution,
//!   figure hygiene, zero-width stripping, and duplicate heading deduplication
//! - `live_dom_snapshot_js()` Node/V8 syntax & execution verification
//! - `< 15 ms` performance budget on realistic real-world pages.

use omasium_extract::{
    AdapterKind, Block, Confidence, ExtractMode, ExtractOptions, Inline,
    LIVE_DOM_SNAPSHOT_MAX_HTML_BYTES, LiveDomSnapshot, extract_html, live_dom_snapshot_js,
};
use std::process::Command;
use std::time::Instant;

const WIKIPEDIA_VECTOR_HTML: &str = include_str!("fixtures/wikipedia_vector2022_rust.html");
const SPA_NOMAD_WATCH_HTML: &str = include_str!("fixtures/spa_nomad_watch.html");

#[test]
fn wikipedia_vector_2022_article_extracts_clean_prose_figures_math_tables_and_toc() {
    let res = extract_html(
        WIKIPEDIA_VECTOR_HTML,
        &ExtractOptions {
            mode: ExtractMode::Article,
            base_url: Some("https://en.wikipedia.org/wiki/Rust_(programming_language)".to_owned()),
            ..ExtractOptions::default()
        },
    )
    .expect("wikipedia extraction");

    assert_eq!(res.report.adapter, AdapterKind::Wikipedia);
    assert_eq!(res.report.confidence, Confidence::High);
    assert_eq!(
        res.document.metadata.title.as_deref(),
        Some("Rust (programming language)")
    );
    assert!(
        res.report.stripped_nodes >= 25,
        "expected aggressive MediaWiki chrome stripping, got {}",
        res.report.stripped_nodes
    );

    // Title H1 followed IMMEDIATELY by the opening lead paragraph (zero infobox/hatnote/ambox clutter).
    assert!(
        matches!(
            res.document.blocks.first(),
            Some(Block::Heading { level: 1, .. })
        ),
        "expected H1 title first, got {:?}",
        res.document.blocks.first()
    );
    match res.document.blocks.get(1) {
        Some(Block::Paragraph(inlines)) => {
            let lead = omasium_extract::emit_markdown(
                &omasium_extract::DocumentAst {
                    blocks: vec![Block::Paragraph(inlines.clone())],
                    ..Default::default()
                },
                omasium_extract::HeaderFormat::None,
            );
            assert!(
                lead.starts_with("**Rust** is a general-purpose"),
                "lead paragraph must start immediately under title, got: {lead}"
            );
        }
        other => panic!("expected immediate lead paragraph at blocks[1], got {other:?}"),
    }

    // Forbidden MediaWiki chrome & clutter must be completely absent in Article mode.
    for noise in [
        "[edit]",
        "[citation needed]",
        "From Wikipedia, the free encyclopedia",
        "Redirected from Rust lang",
        "For other uses, see",
        "This article needs additional citations",
        "Designed by",
        "Typing discipline",
        "Jump to content",
        "Toggle table of contents",
        "92 languages",
        "Random article",
        "Wikimedia Commons has media",
        "Programming languages",
        "Side navigation series",
        "Systems programming languages",
        "Retrieved 2026-12-01",
        "Retrieved from",
        "Appearance: Small",
        "Text is available under CC BY-SA",
    ] {
        assert!(
            !res.markdown.contains(noise),
            "Wikipedia noise `{noise}` leaked into Markdown:\n{}",
            res.markdown
        );
    }

    // Figure must resolve protocol-relative `//upload.wikimedia.org/...` (with comma in filename!)
    // to `https://` and attach caption without duplicating it as a separate body paragraph.
    let figures: Vec<&Block> = res
        .document
        .blocks
        .iter()
        .filter(|b| matches!(b, Block::Figure { .. }))
        .collect();
    assert_eq!(figures.len(), 1, "expected 1 figure in Wikipedia article");
    if let Block::Figure {
        src, alt, caption, ..
    } = figures[0]
    {
        assert_eq!(
            src,
            "https://upload.wikimedia.org/wikipedia/commons/thumb/d/d5/Rust,_logo.png/440px-Rust,_logo.png"
        );
        assert_eq!(alt, "Rust gear emblem");
        assert!(caption.is_some(), "expected figure caption");
    }
    // Caption must appear exactly once (only inside Figure, never duplicated as a body paragraph).
    assert_eq!(
        res.markdown.matches("Rust Foundation").count(),
        1,
        "figcaption must not be duplicated:\n{}",
        res.markdown
    );

    // Relative wiki links resolve cleanly to absolute `https://en.wikipedia.org/wiki/...` URLs.
    assert!(
        res.markdown
            .contains("[programming language](https://en.wikipedia.org/wiki/Programming_language)")
    );
    assert!(
        res.markdown
            .contains("[Rust Foundation](https://en.wikipedia.org/wiki/Rust_Foundation)")
    );

    // MediaWiki `.mwe-math-element` annotations extract cleanly (despite `display:none` on `.mwe-math-mathml-a11y`).
    assert!(
        res.markdown.contains("$O(1)$"),
        "expected inline Wikipedia TeX:\n{}",
        res.markdown
    );
    assert!(
        res.markdown.contains("$$\nT(n) = \\sum_{i=1}^{n} c_i\n$$"),
        "expected display Wikipedia TeX:\n{}",
        res.markdown
    );

    // `.wikitable` preserved as clean GFM table.
    assert!(res.markdown.contains("| Edition"));
    assert!(res.markdown.contains("| Rust 2024"));

    // Footnote refs & definitions preserved cleanly without `^` backlinks or accessdate.
    assert!(res.markdown.contains("[^1]"));
    assert!(res.markdown.contains(
        "[^1]: Klabnik, Steve. [The Rust Programming Language](https://doc.rust-lang.org/book/)."
    ));
    assert_eq!(res.document.footnotes.len(), 2);

    // Clean headings TOC (empty `References` and `External links` headings pruned).
    let heading_titles: Vec<&str> = res
        .report
        .headings
        .iter()
        .map(|h| h.text.as_str())
        .collect();
    assert_eq!(
        heading_titles,
        vec![
            "Rust (programming language)",
            "History",
            "Design",
            "Memory safety",
            "Editions",
        ]
    );
    assert_eq!(res.report.headings[1].id.as_deref(), Some("History"));
    assert_eq!(res.report.headings[3].id.as_deref(), Some("Memory_safety"));
}

#[test]
fn wikipedia_full_mode_preserves_compact_infobox_facts() {
    let res = extract_html(
        WIKIPEDIA_VECTOR_HTML,
        &ExtractOptions {
            mode: ExtractMode::Full,
            base_url: Some("https://en.wikipedia.org/wiki/Rust_(programming_language)".to_owned()),
            ..ExtractOptions::default()
        },
    )
    .expect("wikipedia full mode extraction");

    // In Full mode, compact infobox key facts are rendered as a clean 2-column table.
    assert!(
        res.markdown.contains("| Rust") && res.markdown.contains("| Value"),
        "expected compact infobox table in Full mode:\n{}",
        res.markdown
    );
    assert!(res.markdown.contains("| Paradigm"));
    assert!(res.markdown.contains("| Designed by"));
    assert!(res.markdown.contains("| License"));
}

#[test]
fn modern_spa_nomad_watch_strips_hidden_modals_nav_and_preserves_main_content() {
    let res = extract_html(
        SPA_NOMAD_WATCH_HTML,
        &ExtractOptions {
            mode: ExtractMode::Article,
            base_url: Some("https://nomad.watch/".to_owned()),
            ..ExtractOptions::default()
        },
    )
    .expect("spa extraction");

    assert_eq!(res.report.adapter, AdapterKind::Article);
    // Honest low/medium confidence for an interactive directory/dashboard SPA (never falsely High).
    assert_ne!(
        res.report.confidence,
        Confidence::High,
        "interactive SPA without sustained prose must not falsely claim High confidence"
    );
    assert_eq!(
        res.report.confidence,
        Confidence::Low,
        "card-grid interactive SPA with buttons and zero sustained prose should trigger Low confidence notice"
    );

    assert!(
        res.report.stripped_hidden_nodes >= 2,
        "expected hidden modal + cookie dialog stripped, got {}",
        res.report.stripped_hidden_nodes
    );
    assert!(res.report.stripped_nodes >= 15);

    // Hidden modals, sticky nav, search form, region pills (>0.55 link density),
    // repeated chrome buttons/labels, tracking pixels, avatars, and footer link farm must be stripped.
    for noise in [
        "SECRET_HIDDEN_LOGIN_MODAL",
        "SECRET_COOKIE_DIALOG",
        "Continue with GitHub",
        "Accept all",
        "Sign in",
        "Cost Index",
        "Latin America",
        "Oceania",
        "Bookmark",
        "Compare",
        "Privacy Policy",
        "Terms of Service",
        "API Docs",
        "tracker.nomad.watch",
        "curator-1.png",
        "brand.png",
    ] {
        assert!(
            !res.markdown.contains(noise),
            "SPA chrome/hidden payload `{noise}` leaked into Markdown:\n{}",
            res.markdown
        );
    }

    // Duplicate mobile/desktop H1 title must appear only once.
    assert_eq!(
        res.markdown
            .matches("Live City Index for Remote Workers")
            .count(),
        1,
        "duplicate title heading should be deduplicated:\n{}",
        res.markdown
    );

    // Main content (city cards, figures with resolved URLs, metrics, comparison table) stays readable.
    for expected in [
        "[Lisbon, Portugal](https://nomad.watch/cities/lisbon)",
        "[Tokyo, Japan](https://nomad.watch/cities/tokyo)",
        "[Medellín, Colombia](https://nomad.watch/cities/medellin)",
        "[Tallinn, Estonia](https://nomad.watch/cities/tallinn)",
        "https://nomad.watch/images/lisbon-800.jpg",
        "https://nomad.watch/images/tokyo-800.jpg",
        "185 Mbps fiber",
        "| City",
        "| Tallinn",
    ] {
        assert!(
            res.markdown.contains(expected),
            "expected main SPA content `{expected}` missing from Markdown:\n{}",
            res.markdown
        );
    }
}

#[test]
fn data_omasium_hidden_and_url_resolution_and_figure_and_zero_width_hygiene() {
    let html = concat!(
        "<!doctype html><html><head>",
        "<title>URL &amp; Hygiene Test</title>",
        "</head><body><article>",
        "<h1>URL &amp; Hygiene\u{200B}\u{FEFF} Test</h1>",
        "<h2>URL &amp; Hygiene Test</h2>",
        "<p>Visible\u{200B}\u{200C}\u{00AD}\u{2060}   prose\u{00A0}\u{00A0}with emoji 👨‍👩‍👧 intact, plus ",
        "<a href=\"./local\">relative dot</a>, ",
        "<a href=\"/root/path\">root path</a>, ",
        "<a href=\"//cdn.example.org/lib.js\">proto-rel</a>, and ",
        "<a href=\"#details\">fragment link</a>.</p>",
        "<div data-omasium-hidden=\"1\">HIDDEN_ONE</div>",
        "<div data-omasium-hidden=\"true\">HIDDEN_TRUE</div>",
        "<div data-omasium-hidden>HIDDEN_EMPTY_ATTR</div>",
        "<div data-omasium-hidden=\"0\"><p>VISIBLE_ZERO_ATTR stays present in the extracted article body with clear prose.</p></div>",
        "<figure>",
        "  <img src=\"//cdn.example.org/hero.png\" alt=\"Hero diagram\" width=\"640\" height=\"360\">",
        "  <figcaption>Figure caption attached cleanly.</figcaption>",
        "</figure>",
        "<figure>",
        "  <img src=\"data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg'/>\" alt=\"spacer\">",
        "  <figcaption>SHOULD_NOT_LEAK_AS_PARAGRAPH</figcaption>",
        "</figure>",
        "<figure>",
        "  <img src=\"https://ads.example.org/1x1.png\" width=\"1\" height=\"1\" alt=\"tracker\">",
        "  <figcaption>TRACKER_CAPTION_MUST_NOT_LEAK</figcaption>",
        "</figure>",
        "<h2 id=\"details\">Details</h2>",
        "<h2 id=\"details-dup\">Details</h2>",
        "<p>Closing paragraph confirming accurate element removal counting and clean headings.</p>",
        "</article></body></html>",
    );

    let res = extract_html(
        html,
        &ExtractOptions {
            mode: ExtractMode::Article,
            base_url: Some(
                "https://docs.example.org/guides/reader.html?utm_source=test".to_owned(),
            ),
            ..ExtractOptions::default()
        },
    )
    .expect("hygiene extract");

    // `data-omasium-hidden="1"` / `"true"` / `""` stripped, `"0"` preserved.
    assert!(!res.markdown.contains("HIDDEN_ONE"));
    assert!(!res.markdown.contains("HIDDEN_TRUE"));
    assert!(!res.markdown.contains("HIDDEN_EMPTY_ATTR"));
    assert!(res.markdown.contains("VISIBLE_ZERO_ATTR"));
    assert!(res.report.stripped_hidden_nodes >= 3);

    // Relative, protocol-relative, and fragment URLs all resolved cleanly.
    assert!(
        res.markdown
            .contains("[relative dot](https://docs.example.org/guides/local)")
    );
    assert!(
        res.markdown
            .contains("[root path](https://docs.example.org/root/path)")
    );
    assert!(
        res.markdown
            .contains("[proto-rel](https://cdn.example.org/lib.js)")
    );
    assert!(
        res.markdown
            .contains("[fragment link](https://docs.example.org/guides/reader.html#details)")
    );

    // Zero-width characters stripped & whitespace collapsed, emoji ZWJ preserved.
    assert!(!res.markdown.contains('\u{200B}'));
    assert!(!res.markdown.contains('\u{200C}'));
    assert!(!res.markdown.contains('\u{FEFF}'));
    assert!(!res.markdown.contains('\u{00AD}'));
    assert!(!res.markdown.contains('\u{2060}'));
    assert!(res.markdown.contains("Visible prose with emoji 👨‍👩‍👧 intact"));

    // Valid figure resolved & preserved; skipped spacer/tracking figures do NOT leak captions.
    let figures: Vec<&Block> = res
        .document
        .blocks
        .iter()
        .filter(|b| matches!(b, Block::Figure { .. }))
        .collect();
    assert_eq!(figures.len(), 1);
    if let Block::Figure { src, caption, .. } = figures[0] {
        assert_eq!(src, "https://cdn.example.org/hero.png");
        assert!(caption.is_some());
    }
    assert!(!res.markdown.contains("SHOULD_NOT_LEAK_AS_PARAGRAPH"));
    assert!(!res.markdown.contains("TRACKER_CAPTION_MUST_NOT_LEAK"));

    // Duplicate title heading (`H2` matching `H1`) and consecutive duplicate `Details` heading removed.
    assert_eq!(res.markdown.matches("URL & Hygiene Test").count(), 1);
    assert_eq!(res.markdown.matches("## Details").count(), 1);
    assert!(res.report.stripped_nodes >= 7);

    // Protocol-relative image resolves to `https://` even when `base_url` is `None`.
    let no_base = extract_html(
        r#"<article><figure><img src="//upload.wikimedia.org/a.png" width="400" height="300" alt="A"></figure></article>"#,
        &ExtractOptions::default(),
    )
    .expect("no base extract");
    assert!(
        no_base
            .markdown
            .contains("https://upload.wikimedia.org/a.png")
    );
}

#[test]
fn live_dom_snapshot_js_node_syntax_and_execution_contract() {
    let script = live_dom_snapshot_js();
    assert!(script.contains("data-omasium-hidden"));
    assert!(script.contains("getComputedStyle"));
    assert!(script.contains("getSelection"));
    assert!(script.contains("4 * 1024 * 1024"));

    // Skip Node execution gracefully only if `node` is not installed on this machine.
    if Command::new("node").arg("--version").output().is_err() {
        return;
    }

    let harness = r#"
const vm = require("vm");
const script = process.env.SNAPSHOT_JS;

// Minimal zero-dependency DOM mock implementing cloneNode(true), getComputedStyle,
// live href/src resolution, and getSelection() without mutating live nodes.
class MockEl {
  constructor(tag, attrs = {}, text = "", computed = null, liveProps = {}) {
    this.tagName = tag.toUpperCase();
    this.attrs = { ...attrs };
    this.text = text;
    this.computed = computed || { display: "block", visibility: "visible", opacity: "1" };
    this.liveProps = liveProps;
    this.children = [];
    this.parentNode = null;
  }
  appendChild(child) {
    child.parentNode = this;
    this.children.push(child);
    return child;
  }
  removeChild(child) {
    const i = this.children.indexOf(child);
    if (i >= 0) this.children.splice(i, 1);
    child.parentNode = null;
    return child;
  }
  get className() { return this.attrs.class || ""; }
  hasAttribute(k) { return Object.prototype.hasOwnProperty.call(this.attrs, k); }
  getAttribute(k) { return this.hasAttribute(k) ? this.attrs[k] : null; }
  setAttribute(k, v) { this.attrs[k] = String(v); }
  get href() { return this.liveProps.href !== undefined ? this.liveProps.href : this.attrs.href; }
  get src() { return this.liveProps.src !== undefined ? this.liveProps.src : this.attrs.src; }
  get currentSrc() { return this.liveProps.currentSrc || ""; }
  cloneNode(deep) {
    const c = new MockEl(this.tagName, { ...this.attrs }, this.text, null, {});
    if (deep) {
      for (const ch of this.children) c.appendChild(ch.cloneNode(true));
    }
    return c;
  }
  get innerHTML() {
    let s = this.text || "";
    for (const ch of this.children) s += ch.outerHTML;
    return s;
  }
  get outerHTML() {
    const tag = this.tagName.toLowerCase();
    const attrStr = Object.entries(this.attrs)
      .map(([k, v]) => ` ${k}="${String(v).replace(/"/g, "&quot;")}"`)
      .join("");
    if (tag === "img" || tag === "meta" || tag === "link") {
      return `<${tag}${attrStr}>`;
    }
    return `<${tag}${attrStr}>${this.innerHTML}</${tag}>`;
  }
}

const htmlEl = new MockEl("html", { lang: "en" });
const headEl = htmlEl.appendChild(new MockEl("head"));
headEl.appendChild(new MockEl("script", { type: "application/ld+json" }, '{"@type":"Article","headline":"Live Snapshot Title"}'));
headEl.appendChild(new MockEl("script", {}, "window.__HUGE_BUNDLE__ = 1;"));
headEl.appendChild(new MockEl("style", {}, "body { color: black; }"));

const bodyEl = htmlEl.appendChild(new MockEl("body"));
const article = bodyEl.appendChild(new MockEl("article"));
article.appendChild(new MockEl("h1", {}, "Live Snapshot Title"));
const visibleP = article.appendChild(new MockEl("p", {}, "Visible paragraph with link: "));
visibleP.appendChild(new MockEl("a", { href: "/docs/live" }, "Live Docs", null, { href: "https://example.org/docs/live" }));
const fig = article.appendChild(new MockEl("figure"));
fig.appendChild(new MockEl("img", { src: "//cdn.example.org/pic.png", alt: "Pic" }, "", null, { currentSrc: "https://cdn.example.org/pic-2x.png" }));
fig.appendChild(new MockEl("figcaption", {}, "Snapshot caption"));

const hiddenDisplay = bodyEl.appendChild(new MockEl("div", {}, "HIDDEN_BY_DISPLAY_NONE", { display: "none", visibility: "visible", opacity: "1" }));
const hiddenVis = bodyEl.appendChild(new MockEl("div", {}, "HIDDEN_BY_VISIBILITY", { display: "block", visibility: "hidden", opacity: "1" }));
const hiddenOp = bodyEl.appendChild(new MockEl("div", {}, "HIDDEN_BY_OPACITY", { display: "block", visibility: "visible", opacity: "0" }));

const metaMap = {
  'link[rel~="canonical"]': new MockEl("link", { rel: "canonical", href: "https://example.org/live" }),
  'meta[property="og:site_name"]': new MockEl("meta", { property: "og:site_name", content: "Example Site" }),
  'meta[name="author"]': new MockEl("meta", { name: "author", content: "Jane Doe" }),
  'meta[property="article:published_time"]': new MockEl("meta", { property: "article:published_time", content: "2026-12-17" }),
};

const selectionFrag = new MockEl("p", {}, "Selected snippet");
const doc = {
  URL: "https://example.org/live",
  title: "Live Snapshot Title",
  documentElement: htmlEl,
  querySelector: (sel) => metaMap[sel] || null,
  createElement: (tag) => new MockEl(tag),
};
const win = {
  getComputedStyle: (el) => el.computed,
  getSelection: () => ({
    rangeCount: 1,
    isCollapsed: false,
    toString: () => "Selected snippet",
    getRangeAt: () => ({ cloneContents: () => selectionFrag.cloneNode(true) }),
  }),
};

const raw = vm.runInNewContext(script, {
  window: win,
  document: doc,
  location: { href: "https://example.org/live" },
  TextEncoder,
});

// Only visible consent or subscription prompts should veto automatic entry.
for (const visible of [true, false]) {
  const page = JSON.parse(vm.runInNewContext(script, {
    window: win, document: { ...doc, querySelectorAll: selector => selector.includes("paywall")
      ? [{ getClientRects: () => [1], checkVisibility: () => visible }] : [] },
    location: { href: doc.URL }, TextEncoder,
  }));
  if (page.html.includes("data-omasium-skip-auto-reader") !== visible) {
    throw new Error("Incorrect automatic Reader decision for a subscription prompt");
  }
}

// Form interaction must veto automatic entry without leaking the typed value.
const draft = JSON.parse(vm.runInNewContext(script, {
  window: win, document: { ...doc, querySelectorAll: () => [
    { type: "text", value: "private draft", defaultValue: "", getClientRects: () => [1] }
  ] }, location: { href: doc.URL }, TextEncoder,
}));
if (!draft.html.includes("data-omasium-skip-auto-reader") ||
    draft.html.includes("private draft") || htmlEl.hasAttribute("data-omasium-skip-auto-reader")) {
  throw new Error("Invalid auto-reader form marker");
}

// Verify live DOM was NEVER mutated.
if (
  hiddenDisplay.hasAttribute("data-omasium-hidden") ||
  hiddenVis.hasAttribute("data-omasium-hidden") ||
  hiddenOp.hasAttribute("data-omasium-hidden")
) {
  throw new Error("Live DOM was mutated!");
}

// Verify 4 MiB bounding on oversized DOM.
const bigHtml = new MockEl("html");
const bigBody = bigHtml.appendChild(new MockEl("body"));
bigBody.appendChild(new MockEl("p", {}, "A".repeat(5 * 1024 * 1024)));
const boundedRaw = vm.runInNewContext(script, {
  window: { getComputedStyle: () => ({ display: "block", visibility: "visible", opacity: "1" }), getSelection: () => null },
  document: { URL: "https://example.org/big", title: "Big", documentElement: bigHtml, querySelector: () => null, createElement: (t) => new MockEl(t) },
  location: { href: "https://example.org/big" },
  TextEncoder,
});
const bounded = JSON.parse(boundedRaw);
if (Buffer.byteLength(bounded.html, "utf8") > 4 * 1024 * 1024) {
  throw new Error("Snapshot HTML exceeded 4 MiB bound!");
}

process.stdout.write(raw);
"#;

    let output = Command::new("node")
        .arg("-e")
        .arg(harness)
        .env("SNAPSHOT_JS", script)
        .output()
        .expect("run node harness");

    assert!(
        output.status.success(),
        "live_dom_snapshot_js failed in Node:\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json_payload = String::from_utf8(output.stdout).expect("utf8 json");
    let snap: LiveDomSnapshot =
        serde_json::from_str(&json_payload).expect("deserialize LiveDomSnapshot");

    assert_eq!(snap.url, "https://example.org/live");
    assert_eq!(snap.title, "Live Snapshot Title");
    assert_eq!(
        snap.canonical_url.as_deref(),
        Some("https://example.org/live")
    );
    assert_eq!(snap.site_name.as_deref(), Some("Example Site"));
    assert_eq!(snap.author.as_deref(), Some("Jane Doe"));
    assert_eq!(snap.published_at.as_deref(), Some("2026-12-17"));
    assert_eq!(
        snap.selection_html.as_deref(),
        Some("<p>Selected snippet</p>")
    );
    assert!(snap.html.len() <= LIVE_DOM_SNAPSHOT_MAX_HTML_BYTES);
    assert!(snap.html.contains(r#"data-omasium-hidden="1""#));
    assert!(
        snap.html
            .contains(r#"href="https://example.org/docs/live""#)
    );
    assert!(
        snap.html
            .contains(r#"src="https://cdn.example.org/pic-2x.png""#)
    );
    // Executable script & style stripped from clone while JSON-LD preserved.
    assert!(!snap.html.contains("__HUGE_BUNDLE__"));
    assert!(snap.html.contains("application/ld+json"));

    // Feed live snapshot directly into `extract_html` and verify end-to-end pruning!
    let extracted = extract_html(
        &snap.html,
        &ExtractOptions {
            mode: ExtractMode::Article,
            base_url: Some(snap.url.clone()),
            ..ExtractOptions::default()
        },
    )
    .expect("extract from live snapshot");

    assert!(!extracted.markdown.contains("HIDDEN_BY_DISPLAY_NONE"));
    assert!(!extracted.markdown.contains("HIDDEN_BY_VISIBILITY"));
    assert!(!extracted.markdown.contains("HIDDEN_BY_OPACITY"));
    assert!(extracted.report.stripped_hidden_nodes >= 3);
    assert!(
        extracted
            .markdown
            .contains("[Live Docs](https://example.org/docs/live)")
    );
    assert!(
        extracted
            .markdown
            .contains("https://cdn.example.org/pic-2x.png")
    );
    assert!(extracted.document.blocks.iter().any(|b| matches!(
        b,
        Block::Figure {
            caption: Some(_),
            ..
        }
    )));
    assert!(extracted.document.blocks.iter().any(|b| {
        matches!(b, Block::Paragraph(inls) if inls.iter().any(|i| matches!(i, Inline::Link { .. })))
    }));
}

#[test]
fn wikipedia_and_spa_extraction_stay_under_15ms_budget() {
    // Expand both fixtures to realistic ~40 KiB real-world page sizes.
    let wiki_section = r##"
      <div class="mw-heading mw-heading2"><h2 id="S">Section</h2><span class="mw-editsection">[edit]</span></div>
      <p>Rust provides deterministic ownership semantics and zero-cost abstractions for <a href="/wiki/Systems_programming">systems programming</a>.<sup class="reference"><a href="#cite_note-1">[1]</a></sup></p>
    "##;
    let big_wiki = WIKIPEDIA_VECTOR_HTML.replace(
        "<div class=\"mw-heading mw-heading2\">\n                <h2 id=\"References\">",
        &format!(
            "{}<div class=\"mw-heading mw-heading2\">\n                <h2 id=\"References\">",
            wiki_section.repeat(80)
        ),
    );
    assert!(big_wiki.len() > 25_000);

    let wiki_opts = ExtractOptions {
        mode: ExtractMode::Article,
        base_url: Some("https://en.wikipedia.org/wiki/Rust_(programming_language)".to_owned()),
        ..ExtractOptions::default()
    };
    let _ = extract_html(&big_wiki, &wiki_opts).expect("wiki warmup");

    let budget_ms = if cfg!(debug_assertions) { 60.0 } else { 15.0 };

    let runs = 5u32;
    let start = Instant::now();
    for _ in 0..runs {
        let r = extract_html(&big_wiki, &wiki_opts).expect("wiki bench");
        assert_eq!(r.report.adapter, AdapterKind::Wikipedia);
    }
    let wiki_avg_ms = start.elapsed().as_secs_f64() * 1000.0 / f64::from(runs);
    assert!(
        wiki_avg_ms < budget_ms,
        "Wikipedia extraction took {wiki_avg_ms:.2} ms (budget < {budget_ms:.1} ms)"
    );

    let spa_opts = ExtractOptions {
        mode: ExtractMode::Article,
        base_url: Some("https://nomad.watch/".to_owned()),
        ..ExtractOptions::default()
    };
    let _ = extract_html(SPA_NOMAD_WATCH_HTML, &spa_opts).expect("spa warmup");

    let start_spa = Instant::now();
    for _ in 0..runs {
        let r = extract_html(SPA_NOMAD_WATCH_HTML, &spa_opts).expect("spa bench");
        assert_ne!(r.report.confidence, Confidence::High);
    }
    let spa_avg_ms = start_spa.elapsed().as_secs_f64() * 1000.0 / f64::from(runs);
    assert!(
        spa_avg_ms < budget_ms,
        "SPA extraction took {spa_avg_ms:.2} ms (budget < {budget_ms:.1} ms)"
    );
}

#[test]
fn spa_without_main_or_article_falls_back_to_highest_density_div() {
    let html = r#"
<!doctype html>
<html>
<head><title>App Dashboard</title></head>
<body>
  <div id="root">
    <div class="app-header">
      <a href="/home">Home</a>
      <a href="/explore">Explore</a>
      <a href="/pricing">Pricing</a>
      <a href="/login">Login</a>
    </div>
    <div class="workspace-shell">
      <div class="sidebar">
        <a href="/s/1">Settings</a>
        <a href="/s/2">Billing</a>
        <a href="/s/3">Team</a>
      </div>
      <div class="dashboard-content">
        <h1>Cluster Health Overview</h1>
        <div class="metric-card">
          <h2>eu-central-1</h2>
          <p>Latency 11 ms · 99.98% uptime · 42 active nodes healthy.</p>
          <button>Inspect</button>
        </div>
        <div class="metric-card">
          <h2>us-east-1</h2>
          <p>Latency 18 ms · 99.99% uptime · 64 active nodes healthy.</p>
          <button>Inspect</button>
        </div>
        <div class="metric-card">
          <h2>ap-northeast-1</h2>
          <p>Latency 24 ms · 99.95% uptime · 28 active nodes healthy.</p>
          <button>Inspect</button>
        </div>
      </div>
    </div>
    <div class="footer-links">
      <a href="/terms">Terms</a>
      <a href="/privacy">Privacy</a>
      <a href="/security">Security</a>
      <a href="/status">Status</a>
    </div>
  </div>
</body>
</html>
"#;

    let res = extract_html(
        html,
        &ExtractOptions {
            mode: ExtractMode::Article,
            base_url: Some("https://dash.example.dev/".to_owned()),
            ..ExtractOptions::default()
        },
    )
    .expect("div-only spa extract");

    assert!(res.markdown.contains("Cluster Health Overview"));
    assert!(res.markdown.contains("eu-central-1"));
    assert!(res.markdown.contains("us-east-1"));
    assert!(res.markdown.contains("ap-northeast-1"));
    assert!(!res.markdown.contains("Billing"));
    assert!(!res.markdown.contains("Privacy"));
    assert!(!res.markdown.contains("Pricing"));
    assert_eq!(res.report.confidence, Confidence::Low);
}

#[test]
fn wikipedia_dom_marker_detection_without_base_url_and_resolved_cite_links_and_picture_figures() {
    let html = r##"
<!doctype html>
<html>
<head>
  <title>Wayland - Wikipedia</title>
  <link rel="canonical" href="https://en.wikipedia.org/wiki/Wayland_(protocol)">
</head>
<body>
  <h1 id="firstHeading">Wayland</h1>
  <div id="mw-content-text">
    <div class="mw-parser-output">
      <p><b>Wayland</b> is a <a href="/wiki/Display_server">display server</a> protocol designed for modern Linux desktops.<sup class="reference"><a href="https://en.wikipedia.org/wiki/Wayland_(protocol)#cite_note-wl-1">[1]</a></sup></p>
      <div class="thumb tright">
        <div class="thumbinner">
          <picture>
            <source type="image/webp" srcset="//upload.wikimedia.org/wayland-800.webp 800w, //upload.wikimedia.org/wayland-1600.webp 1600w">
            <img src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" alt="Wayland architecture diagram" width="400" height="240">
          </picture>
          <div class="thumbcaption">
            <div class="magnify"><a href="/wiki/File:Wayland.svg">Enlarge</a></div>
            Wayland compositor architecture.
          </div>
        </div>
      </div>
      <p>Clients render directly into shared DMA-BUF surfaces and commit frames atomically to the compositor for tear-free presentation.</p>
      <ol class="references">
        <li id="cite_note-wl-1"><span class="mw-cite-backlink"><a href="#cite_ref-wl-1">^</a></span> Wayland protocol specification.</li>
      </ol>
    </div>
  </div>
</body>
</html>
"##;

    let res = extract_html(html, &ExtractOptions::default()).expect("wiki dom detect");
    assert_eq!(res.report.adapter, AdapterKind::Wikipedia);
    assert_eq!(res.document.metadata.title.as_deref(), Some("Wayland"));
    // Relative `/wiki/Display_server` resolved via `<link rel="canonical">` even with `base_url: None`!
    assert!(
        res.markdown
            .contains("[display server](https://en.wikipedia.org/wiki/Display_server)")
    );
    // Live-snapshot-resolved `#cite_note-wl-1` still turns into `[^wl-1]` cleanly!
    assert!(res.markdown.contains("[^wl-1]"));
    assert!(
        res.markdown
            .contains("[^wl-1]: Wayland protocol specification.")
    );
    // Classic `.thumb` + `<picture><source srcset>` converted cleanly to `Block::Figure`!
    assert!(
        res.markdown
            .contains("https://upload.wikimedia.org/wayland-1600.webp")
    );
    assert!(res.markdown.contains("*Wayland compositor architecture.*"));
    assert!(!res.markdown.contains("Enlarge"));
}

#[test]
fn full_mode_with_include_dialogs_preserves_modal_body_while_article_mode_prunes_it() {
    let html = r##"<!doctype html>
<html>
<head><title>Synthetic Dedicated Server Console</title></head>
<body>
  <main>
    <h1>Hardware</h1>
    <dl>
      <dt>Processor</dt><dd>EPYC 4464P · 12c / 24t</dd>
      <dt>Memory</dt><dd>64 GB DDR5 ECC</dd>
      <dt>Storage</dt><dd>2 x 960 GB NVMe RAID 1</dd>
    </dl>
  </main>
  <dialog open aria-modal="true" role="dialog">
    <h2>Hardware diagnostics</h2>
    <p>SMART quick test running: 42% complete — NVMe0 healthy.</p>
  </dialog>
</body>
</html>"##;

    let article = extract_html(
        html,
        &ExtractOptions {
            mode: ExtractMode::Article,
            ..ExtractOptions::default()
        },
    )
    .expect("article extract");
    assert!(
        !article.markdown.contains("SMART quick test running"),
        "Reader Article mode must continue pruning explicit modal dialogs"
    );

    let full_with_dialogs = extract_html(
        html,
        &ExtractOptions {
            mode: ExtractMode::Full,
            include_dialogs: true,
            ..ExtractOptions::default()
        },
    )
    .expect("full extract with dialogs");
    assert!(full_with_dialogs.markdown.contains("EPYC 4464P"));
    assert!(full_with_dialogs.markdown.contains("64 GB DDR5 ECC"));
    assert!(
        full_with_dialogs
            .markdown
            .contains("SMART quick test running: 42% complete"),
        "Full automation mode with include_dialogs must keep visible modal dialog text:\n{}",
        full_with_dialogs.markdown
    );
}
