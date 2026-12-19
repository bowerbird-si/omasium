//! Popular-site Reader Mode hardening: VRT NWS, Medium (custom-domain publication),
//! Hacker News and Substack fixtures modelled on the live DOM of each site, plus inline
//! regressions for generic cookie / lazy-image / share-cluster / code-line patterns.
//!
//! Every fixture asserts adapter + confidence, harvested metadata, zero boilerplate
//! leakage, preserved prose / headings / figures with absolute URLs, and the
//! `< 15 ms` (release) extraction budget shared with `realweb_hardening.rs`.

use omasium_extract::{
    AdapterKind, Block, Confidence, ExtractMode, ExtractOptions, ExtractResult, HeaderFormat,
    extract_html,
};
use std::time::Instant;

const VRT_HTML: &str = include_str!("fixtures/vrt_nws_article.html");
const VRT_URL: &str =
    "https://www.vrt.be/vrtnws/nl/2026/12/17/natuurbranden-verschuiven-richting-wallonie/";
const MEDIUM_HTML: &str = include_str!("fixtures/medium_article.html");
const MEDIUM_URL: &str = "https://deepnotes.example.com/why-your-gradient-checks-lie-4f2a9c1b7e3d";
const HN_HTML: &str = include_str!("fixtures/hackernews_thread.html");
const HN_URL: &str = "https://news.ycombinator.com/item?id=41234567";
const SUBSTACK_HTML: &str = include_str!("fixtures/substack_post.html");
const SUBSTACK_URL: &str = "https://www.slowthoughts.example/p/the-quiet-economics-of-tide-pools";

fn extract(html: &str, url: &str, mode: ExtractMode) -> ExtractResult {
    extract_html(
        html,
        &ExtractOptions {
            mode,
            base_url: Some(url.to_owned()),
            header: HeaderFormat::None,
            ..ExtractOptions::default()
        },
    )
    .expect("extraction succeeds")
}

fn assert_absent(md: &str, needles: &[&str]) {
    for needle in needles {
        assert!(
            !md.contains(needle),
            "boilerplate {needle:?} leaked into reader output:\n{md}"
        );
    }
}

fn assert_present(md: &str, needles: &[&str]) {
    for needle in needles {
        assert!(
            md.contains(needle),
            "expected {needle:?} in reader output:\n{md}"
        );
    }
}

fn figures(res: &ExtractResult) -> Vec<(&str, &str, bool)> {
    res.document
        .blocks
        .iter()
        .filter_map(|b| match b {
            Block::Figure {
                src, alt, caption, ..
            } => Some((src.as_str(), alt.as_str(), caption.is_some())),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// VRT NWS
// ---------------------------------------------------------------------------

#[test]
fn vrt_nws_article_is_clean_dutch_article_with_hero_kicker_and_quote() {
    let res = extract(VRT_HTML, VRT_URL, ExtractMode::Article);
    let md = &res.markdown;

    assert_eq!(res.report.adapter, AdapterKind::Article);
    assert_eq!(res.report.confidence, Confidence::High);
    let meta = &res.document.metadata;
    assert_eq!(
        meta.title.as_deref(),
        Some(
            "Natuurbranden verschuiven richting Wallonië: aantal branden bijna vijf keer hoger dan gemiddeld"
        ),
        "the ` | VRT NWS Nieuws` site suffix must be stripped"
    );
    assert_eq!(meta.author.as_deref(), Some("Lotte Vermeulen"));
    assert_eq!(meta.published.as_deref(), Some("2026-12-17"));
    assert_eq!(meta.canonical_url.as_deref(), Some(VRT_URL));

    // H1 first, kicker, hero figure with caption, then the standfirst.
    assert!(
        matches!(
            res.document.blocks.first(),
            Some(Block::Heading { level: 1, .. })
        ),
        "expected the H1 first, got {:?}",
        res.document.blocks.first()
    );
    assert!(md.starts_with("# Natuurbranden verschuiven richting Wallonië"));
    assert_present(
        md,
        &[
            "[Dossier Natuurbranden](https://www.vrt.be/vrtnws/nl/dossiers/2026/07/natuurbranden/)",
            "![Brandweerlui blussen een heidebrand in de Hoge Venen](https://images.vrt.be/width1280/2026/12/17/hoge-venen-brand.jpg)",
            "*Brandweerlui aan het werk in de Hoge Venen deze zomer. © Belga*",
            "België telde dit jaar 287 natuurbranden",
            "## Juli en augustus waren piekmaanden",
            "## Preventie en herstel",
            "> Echte kruinbranden blijven gelukkig de uitzondering",
            "Professor Jan Baetens (UGent)",
            // Inline glossary buttons keep their text inside the paragraph.
            "Ook de verbrande oppervlakte lag in Wallonië opvallend hoger.",
            // Tracking params stripped from in-body links.
            "[laagste in 24 jaar](https://www.vrt.be/vrtnws/nl/2026/12/15/wereldwijde-uitstoot-natuurbranden-recordlaag/)",
        ],
    );
    let figs = figures(&res);
    assert_eq!(
        figs.len(),
        1,
        "only the hero survives (no teaser thumbnails): {figs:?}"
    );
    assert!(figs[0].2, "hero keeps its caption");

    let kicker = md.find("[Dossier Natuurbranden]").unwrap();
    let hero = md.find("![Brandweerlui").unwrap();
    let standfirst = md.find("België telde dit jaar").unwrap();
    assert!(
        kicker < hero && hero < standfirst,
        "kicker → hero → standfirst order:\n{md}"
    );

    assert_absent(
        md,
        &[
            "Lees ook",
            "Bekijk ook",
            "dronebeelden",
            "Europa warmt twee keer sneller",
            "ECB verhoogt",
            "Artikel luisteren",
            "4min",
            "Meer info",
            "Vergroten",
            "Blijf op de hoogte",
            "Schrijf je hier in",
            "Onze Planeet",
            "Meer weten over",
            "Meest gelezen",
            "NWS kort",
            "Ontdek het hier",
            "cookies",
            "Alles aanvaarden",
            "Weigeren",
            "Naar hoofdinhoud",
            "Nuttige links",
            "utm_",
        ],
    );
}

// ---------------------------------------------------------------------------
// Medium
// ---------------------------------------------------------------------------

#[test]
fn medium_custom_domain_post_keeps_story_and_drops_meter_chrome() {
    let res = extract(MEDIUM_HTML, MEDIUM_URL, ExtractMode::Article);
    let md = &res.markdown;

    assert_eq!(res.report.adapter, AdapterKind::Article);
    assert_eq!(res.report.confidence, Confidence::High);
    let meta = &res.document.metadata;
    assert_eq!(meta.title.as_deref(), Some("Why Your Gradient Checks Lie"));
    assert_eq!(
        meta.author.as_deref(),
        Some("Mira Okafor"),
        "a profile URL in `article:author` must never become the author"
    );
    assert_eq!(meta.published.as_deref(), Some("2025-03-04"));
    assert_eq!(meta.canonical_url.as_deref(), Some(MEDIUM_URL));

    assert!(md.starts_with("# Why Your Gradient Checks Lie\n"), "{md}");
    assert_present(
        md,
        &[
            "*Numerical gradient checks are only as good as the epsilon you pick — and most people pick wrong.*",
            "*Mira Okafor · 6 min read · Mar 4, 2025*",
            "Every deep learning course teaches the same ritual",
            "[reference implementation](https://github.com/example/gradcheck-demo)",
            "## Failure one: float32 everywhere",
            "## Failure two: kinks",
            "## Failure three: tiny gradients",
            "`eps = 1e-7`",
            "> *A gradient check that never fails is not a test; it is a ritual.*",
            "keep it in your test suite.",
        ],
    );

    // `<br>`-separated lines inside Medium's `<pre><span>` become real newlines.
    assert_present(
        md,
        &[
            "```\ndef numerical_grad(f, x, eps=1e-5):\n    grad = np.zeros_like(x)\n    for i in range(x.size):\n",
            "        grad.flat[i] = (hi - lo) / (2 * eps)\n    return grad\n```",
        ],
    );

    // Figures: `<picture><source srcSet>` with a `role=presentation` img, and a
    // progressive `/freeze/` blur placeholder that must yield to the `<noscript>` original.
    let figs = figures(&res);
    assert_eq!(figs.len(), 2, "{figs:?}");
    assert!(
        figs[0]
            .0
            .starts_with("https://miro.medium.com/v2/resize:fit:1400/")
    );
    assert!(figs[0].2, "figcaption kept");
    assert_eq!(
        figs[1].0,
        "https://miro.medium.com/v2/resize:fit:1400/0*kinks.png"
    );
    assert_eq!(figs[1].1, "Plot of activations crossing zero");
    assert_absent(md, &["/freeze/", "kinks-blur"]);

    assert_absent(
        md,
        &[
            "Sign up",
            "Sign in",
            "Get app",
            "Open in app",
            "m/signin",
            "play.google.com",
            "Follow",
            "1.2K",
            "Listen",
            "Share",
            "Published in",
            "Press enter or click",
            "in your inbox",
            "Enter your email",
            "Subscribe",
            "Written by",
            "8.1K followers",
            "Responses (14)",
            "What are your thoughts",
            "More from Mira Okafor",
            "BatchNorm is a regulariser",
            "Recommended from Medium",
            "Attention from scratch",
            "Machine Learning",
            "Help",
        ],
    );
}

// ---------------------------------------------------------------------------
// Hacker News
// ---------------------------------------------------------------------------

#[test]
fn hackernews_thread_extracts_story_header_and_nested_comment_tree() {
    for mode in [ExtractMode::Article, ExtractMode::Full] {
        let res = extract(HN_HTML, HN_URL, mode);
        let md = &res.markdown;

        assert_eq!(res.report.adapter, AdapterKind::HackerNews, "mode {mode:?}");
        assert_eq!(res.report.confidence, Confidence::High, "mode {mode:?}");
        let meta = &res.document.metadata;
        assert_eq!(
            meta.title.as_deref(),
            Some("Building a write-optimised storage engine in 3,000 lines")
        );
        assert_eq!(meta.author.as_deref(), Some("marisol_k"));
        assert_eq!(meta.published.as_deref(), Some("2026-12-16"));
        assert_eq!(meta.canonical_url.as_deref(), Some(HN_URL));

        assert_present(
            md,
            &[
                "# Building a write-optimised storage engine in 3,000 lines\n",
                // External link with tracking params stripped.
                "**Link:** [https://example.org/blog/2026/12/write-optimised-storage-engine](https://example.org/blog/2026/12/write-optimised-storage-engine)",
                "*412 points · by marisol_k · 4 hours ago · 9 comments*",
                "## Comments",
                // Depth 0 / 1 / 2 map to 1 / 2 / 3 blockquote levels.
                "> **kestrel_dev** · *3 hours ago*",
                "> > **tidepool** · *2 hours ago*",
                "> > > **marisol_k** (OP) · *2 hours ago*",
                "> > **rustacean_ops** · *2 hours ago*",
                "> **btree_fan** · *58 minutes ago*",
                // Paragraph breaks inside a comment survive.
                "until we switched to tiered compaction.\n>\n> The benchmark numbers would be more convincing with fsync enabled, though.",
                // `&gt;` quote lines become nested blockquotes, inline formatting survives.
                "> > > The benchmark numbers would be more convincing with fsync enabled",
                "With *fsync on every commit* the gap shrinks",
                // `<pre><code>` keeps its newlines; truncated link labels are expanded.
                "> > ```\n> > [compaction]\n> > strategy = \"tiered\"\n",
                "[https://example.org/blog/2026/12/tuning-lsm-compaction-for-write-heavy-workloads](https://example.org/blog/2026/12/tuning-lsm-compaction-for-write-heavy-workloads)",
            ],
        );

        // Dead, collapsed (+ hidden children) and deleted comments vanish with their subtree.
        assert_absent(
            md,
            &[
                "spamfarm99",
                "BUY CHEAP",
                "bystander_x",
                "dead comment",
                "lazy_reader",
                "Collapsed parent",
                "hidden_child",
                "ghost_user",
                "[deleted]",
                "[dead]",
                // HN chrome.
                "upvote",
                "[–]",
                "parent",
                "next",
                "reply",
                "hide",
                "favorite",
                "past",
                "add comment",
                "More",
                "Guidelines",
                "Consider applying",
                "Search:",
                "login",
                "utm_",
                "tuning-lsm-compaction-for-...",
            ],
        );

        // Comment order follows the thread.
        let order = [
            "kestrel_dev",
            "tidepool",
            "**marisol_k**",
            "rustacean_ops",
            "btree_fan",
        ]
        .map(|n| md.find(n).unwrap_or_else(|| panic!("{n} missing")));
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    }
}

#[test]
fn hackernews_ask_hn_self_post_renders_toptext_without_link_line() {
    let html = r##"<html lang="en" op="item"><head><title>Ask HN: How do you keep notes? | Hacker News</title></head><body><center>
<table id="hnmain"><tr><td bgcolor="#ff6600"><span class="pagetop"><b class="hnname"><a href="news">Hacker News</a></b><a href="newest">new</a></span></td></tr>
<tr id="bigbox"><td><table class="fatitem">
<tr class="athing submission" id="777"><td class="title"><span class="rank"></span></td><td class="votelinks"><center><a id="up_777" href="vote?id=777&amp;how=up"><div class="votearrow" title="upvote"></div></a></center></td><td class="title"><span class="titleline"><a href="item?id=777">Ask HN: How do you keep notes?</a></span></td></tr>
<tr><td colspan="2"></td><td class="subtext"><span class="subline"><span class="score" id="score_777">57 points</span> by <a href="user?id=quietowl">quietowl</a> <span class="age" title="2026-10-01T08:00:00"><a href="item?id=777">5 hours ago</a></span> | <a href="item?id=777">1&nbsp;comment</a></span></td></tr>
<tr><td colspan="2"></td><td><div class="toptext">I have tried plain text, wikis and outliners.<p>What has actually stuck for you after a few years?</div></td></tr>
</table><table class="comment-tree">
<tr class="athing comtr" id="778"><td><table><tr><td class="ind" indent="0"><img src="s.gif" width="0"></td><td class="votelinks"><center><a href="vote?id=778"><div class="votearrow"></div></a></center></td><td class="default"><div><span class="comhead"><a href="user?id=paperfan">paperfan</a> <span class="age" title="2026-10-01T09:00:00"><a href="item?id=778">4 hours ago</a></span><span class="navs"> | <a href="#">next</a> <a class="togg clicky" href="javascript:void(0)">[–]</a></span></span></div><br>
<div class="comment"><div class="commtext c00">A paper notebook and a single <code>notes.md</code>.</div><div class="reply"><p><font size="1"><u><a href="reply?id=778">reply</a></u></font></div></div></td></tr></table></td></tr>
</table></td></tr></table></center></body></html>"##;
    let res = extract(
        html,
        "https://news.ycombinator.com/item?id=777",
        ExtractMode::Article,
    );
    let md = &res.markdown;
    assert_eq!(res.report.adapter, AdapterKind::HackerNews);
    assert_present(
        md,
        &[
            "# Ask HN: How do you keep notes?",
            "*57 points · by quietowl · 5 hours ago · 1 comment*",
            "I have tried plain text, wikis and outliners.\n\nWhat has actually stuck for you",
            "> **paperfan** · *4 hours ago*",
            "> A paper notebook and a single `notes.md`.",
        ],
    );
    assert_absent(md, &["**Link:**", "reply", "upvote"]);
}

// ---------------------------------------------------------------------------
// Substack
// ---------------------------------------------------------------------------

#[test]
fn substack_custom_domain_post_keeps_header_figures_pullquote_code_and_footnotes() {
    let res = extract(SUBSTACK_HTML, SUBSTACK_URL, ExtractMode::Article);
    let md = &res.markdown;

    assert_eq!(res.report.adapter, AdapterKind::Article);
    assert_eq!(res.report.confidence, Confidence::High);
    let meta = &res.document.metadata;
    assert_eq!(
        meta.title.as_deref(),
        Some("The Quiet Economics of Tide Pools")
    );
    assert_eq!(meta.author.as_deref(), Some("Ines Albrecht"));
    assert_eq!(meta.published.as_deref(), Some("2026-11-02"));
    assert_eq!(meta.canonical_url.as_deref(), Some(SUBSTACK_URL));

    assert!(
        md.starts_with(
            "# The Quiet Economics of Tide Pools\n\n*What a few square metres of rock teach us about scarcity*\n\n*Ines Albrecht · Nov 02, 2026*\n\nAt low tide"
        ),
        "title → subtitle → byline → body:\n{md}"
    );
    assert_present(
        md,
        &[
            "## Rent, but for barnacles",
            "## A tiny simulation",
            "> Disturbance is not the enemy of a tide pool’s diversity. It is the source of it.",
            "binding constraint in the intertidal zone.[^1] That makes",
            "intermediate disturbance hypothesis.[^2] Too little",
            "[^1]: See Paine’s classic exclusion experiments",
            "[^2]: Connell, 1978",
            "*Every square centimetre is spoken for. Photo by the author.*",
            // `<span class="line">` code lines keep their newlines.
            "```python\ndef step(grid, p_storm):\n    cleared = rng.random(grid.shape) < p_storm\n    grid[cleared] = EMPTY\n    return settle(grid)\n```",
            "it might be competition policy.",
        ],
    );
    let figs = figures(&res);
    assert_eq!(figs.len(), 1, "{figs:?}");
    assert!(
        figs[0]
            .0
            .starts_with("https://substackcdn.com/image/fetch/")
    );
    assert!(figs[0].0.contains("tidepool-shelf_1456x970.jpeg"));
    assert_eq!(
        figs[0].1,
        "Mussels and barnacles packed on a rock shelf at low tide"
    );
    assert_eq!(res.document.footnotes.len(), 2);

    assert_absent(
        md,
        &[
            "Subscribe",
            "Sign in",
            "reader-supported publication",
            "Type your email",
            "Share",
            "Like",
            "312",
            "Restack",
            "View comments",
            "Ready for more?",
            "Discussion about this post",
            "Write a comment",
            "Lovely piece",
            "Start your Substack",
            "Get the app",
            "Privacy",
            "avatar",
            "footnote-anchor",
        ],
    );
}

// ---------------------------------------------------------------------------
// Generic patterns
// ---------------------------------------------------------------------------

#[test]
fn generic_news_page_strips_cookie_walls_share_clusters_ads_and_inline_related() {
    let html = r##"<!doctype html><html lang="en"><head><title>Harbour cranes go electric | Portside Daily</title>
<meta property="og:site_name" content="Portside Daily">
<meta name="author" content="Sam Ortega"></head>
<body class="x-overflow-hidden">
<div id="onetrust-consent-sdk"><div id="onetrust-banner-sdk" class="otFloatingRoundedCorner"><p>We use cookies to improve your experience.</p><button id="onetrust-accept-btn-handler">Accept all</button></div></div>
<div id="CybotCookiebotDialog" class="CybotEdge"><h2>This website uses cookies</h2><button>Allow selection</button></div>
<div class="didomi-host"><div class="didomi-popup-notice">Wij gebruiken cookies</div></div>
<header class="site-header"><nav><a href="/">Home</a><a href="/news">News</a></nav></header>
<main><article>
<h1>Harbour cranes go electric</h1>
<div class="share-bar"><a href="https://twitter.com/intent/tweet?url=x">Share on X</a><a href="https://facebook.com/sharer?u=x">Share on Facebook</a><button>Copy link</button></div>
<p>The port authority will replace all twelve diesel gantry cranes with electric models by 2028, cutting local emissions by an estimated nine thousand tonnes a year.</p>
<figure><img src="data:image/svg+xml;base64,PHN2Zy8+" data-src="/media/cranes-large.jpg" alt="Gantry cranes at dusk"><figcaption>The east terminal at dusk.</figcaption></figure>
<p><strong>Related:</strong> <a href="/news/2025/port-expansion">Port expansion plan approved</a></p>
<p>Crane operators were consulted during the tender. The new machines regenerate energy while lowering containers, which feeds back into the terminal's microgrid.</p>
<div class="lazy-wrap"><img class="lazyload" src="data:image/svg+xml,%3Csvg%3E%3C/svg%3E" alt="Control cabin"><noscript><img src="/media/cabin.jpg" alt="Control cabin"></noscript></div>
<div class="ad-slot"><span>Advertisement</span><div class="ad-frame"></div></div>
<div class="hidden"><p>Tailwind-hidden mobile teaser that must not show.</p></div>
<div x-cloak><p>Alpine x-cloak placeholder that must not show.</p></div>
<pre><code><div>fn main() {</div><div>    println!("cranes");</div><div>}</div></code></pre>
<p>Work on the first two cranes starts in March, with the remainder following in phases to keep the terminal open.</p>
<aside class="newsletter"><h3>Get the morning briefing</h3><form><input type="email" placeholder="Your email address"><button>Sign up</button></form></aside>
</article></main>
<footer><p>© Portside Daily</p></footer>
</body></html>"##;
    let res = extract(
        html,
        "https://portside.example/news/2026/cranes",
        ExtractMode::Article,
    );
    let md = &res.markdown;

    assert_eq!(res.report.adapter, AdapterKind::Article);
    assert_eq!(
        res.document.metadata.title.as_deref(),
        Some("Harbour cranes go electric")
    );
    assert_present(
        md,
        &[
            "# Harbour cranes go electric",
            "twelve diesel gantry cranes",
            "![Gantry cranes at dusk](https://portside.example/media/cranes-large.jpg)",
            "![Control cabin](https://portside.example/media/cabin.jpg)",
            "regenerate energy",
            "```\nfn main() {\n    println!(\"cranes\");\n}\n```",
            "Work on the first two cranes starts in March",
        ],
    );
    assert_absent(
        md,
        &[
            "cookies",
            "Accept all",
            "Allow selection",
            "Wij gebruiken",
            "Share on",
            "Copy link",
            "Related:",
            "Port expansion plan",
            "Advertisement",
            "Tailwind-hidden",
            "x-cloak placeholder",
            "morning briefing",
            "Your email",
            "Sign up",
            "data:image",
        ],
    );
}

#[test]
fn github_react_issue_view_extracts_title_and_markdown_comments() {
    let html = r##"<!doctype html><html><head><title>Crash on resize · Issue #42 · acme/widget · GitHub</title>
<meta property="og:site_name" content="GitHub"></head><body>
<div class="application-main"><main>
<div data-testid="issue-viewer-container">
<h1 data-component="PH_Title"><bdi data-testid="issue-title" class="markdown-title">Crash on resize</bdi><span>#42</span></h1>
<div data-testid="issue-body"><div><a data-testid="issue-body-header-author" href="/octo-dev">octo-dev</a> opened 2 days ago</div>
<div data-testid="markdown-body" class="markdown-body"><p>Resizing the window below 200px panics in <code>layout::flex</code>.</p><pre><code>thread 'main' panicked at src/layout.rs:88
attempt to subtract with overflow</code></pre></div></div>
<div class="timeline"><div><div><a data-testid="avatar-link" href="/maint-bot">maint-bot</a></div>
<div data-testid="markdown-body" class="markdown-body"><p>Thanks! Fixed in <a href="/acme/widget/pull/43">#43</a>.</p></div></div></div>
</div></main></div></body></html>"##;
    let res = extract(
        html,
        "https://github.com/acme/widget/issues/42",
        ExtractMode::Article,
    );
    let md = &res.markdown;
    assert_eq!(res.report.adapter, AdapterKind::GitHub);
    assert_present(
        md,
        &[
            "Crash on resize",
            "Resizing the window below 200px panics in `layout::flex`.",
            "attempt to subtract with overflow",
            "octo-dev",
            "maint-bot",
            "[#43](https://github.com/acme/widget/pull/43)",
        ],
    );
}

#[test]
fn wikipedia_first_heading_beats_wikidata_jsonld_short_description_headline() {
    let html = r##"<!doctype html><html lang="en"><head>
<title>Rust (programming language) - Wikipedia</title>
<meta property="og:site_name" content="Wikipedia">
<link rel="canonical" href="https://en.wikipedia.org/wiki/Rust_(programming_language)">
<script type="application/ld+json">{"@context":"https://schema.org","@type":"Article","name":"Rust (programming language)","headline":"memory-safe programming language without garbage collection"}</script>
</head><body class="mediawiki">
<main id="content">
  <h1 id="firstHeading" class="firstHeading mw-first-heading"><span class="mw-page-title-main">Rust (programming language)</span></h1>
  <div id="mw-content-text"><div class="mw-parser-output">
    <p><b>Rust</b> is a general-purpose programming language emphasizing performance, type safety, and concurrency.</p>
    <p>It enforces memory safety without requiring a garbage collector by tracking ownership at compile time.</p>
  </div></div>
</main>
</body></html>"##;
    let res = extract(
        html,
        "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        ExtractMode::Article,
    );
    assert_eq!(res.report.adapter, AdapterKind::Wikipedia);
    assert_eq!(
        res.document.metadata.title.as_deref(),
        Some("Rust (programming language)"),
        "Wikipedia #firstHeading must beat Wikidata's short description in JSON-LD headline"
    );
}

#[test]
fn text_only_kicker_before_h1_is_preserved_for_reader_eyebrow_lifting() {
    let html = r##"<!doctype html><html lang="en"><head><title>Following the Scheldt</title></head>
<body><main><article>
<p class="kicker">Field journal / 07 · East Flanders</p>
<h1>Following the Scheldt</h1>
<p>Morning mist still clings to the towpath along the tidal river as the ferry crosses from Bazel to Hemiksem.</p>
<p>By noon the wind shifts inland and the barges line up below the lock, waiting for high water to carry them south.</p>
</article></main></body></html>"##;
    let res = extract(html, "https://example.org/journal/07", ExtractMode::Article);
    assert!(
        matches!(res.document.blocks.first(), Some(Block::Paragraph(_))),
        "text-only kicker should stay ahead of H1, got {:?}",
        res.document.blocks.first()
    );
    assert!(
        matches!(
            res.document.blocks.get(1),
            Some(Block::Heading { level: 1, .. })
        ),
        "H1 should remain right after the text kicker, got {:?}",
        res.document.blocks.get(1)
    );
}

// ---------------------------------------------------------------------------
// Performance
// ---------------------------------------------------------------------------

#[test]
fn popular_site_fixtures_stay_under_15ms_budget() {
    let budget_ms = if cfg!(debug_assertions) { 60.0 } else { 15.0 };
    let cases = [
        (VRT_HTML, VRT_URL, AdapterKind::Article),
        (MEDIUM_HTML, MEDIUM_URL, AdapterKind::Article),
        (HN_HTML, HN_URL, AdapterKind::HackerNews),
        (SUBSTACK_HTML, SUBSTACK_URL, AdapterKind::Article),
    ];
    for (html, url, adapter) in cases {
        let _ = extract(html, url, ExtractMode::Article);
        let runs = 5u32;
        let start = Instant::now();
        for _ in 0..runs {
            let r = extract(html, url, ExtractMode::Article);
            assert_eq!(r.report.adapter, adapter);
        }
        let avg_ms = start.elapsed().as_secs_f64() * 1000.0 / f64::from(runs);
        assert!(
            avg_ms < budget_ms,
            "{url} extraction took {avg_ms:.2} ms (budget < {budget_ms:.1} ms)"
        );
    }
}

#[test]
fn hacker_news_lists_preserve_rank_and_discussion_links() {
    for mode in [ExtractMode::Article, ExtractMode::Full] {
        let result = extract(
            include_str!("fixtures/hackernews_list.html"),
            "https://news.ycombinator.com/news?p=2",
            mode,
        );
        assert_eq!(result.report.adapter, AdapterKind::HackerNews);
        assert_present(
            &result.markdown,
            &[
                "31.",
                "New compiler",
                "example.com/story",
                "42 points",
                "alice",
                "2 hours ago",
                "[8 comments](https://news.ycombinator.com/item?id=123)",
                "Ask HN",
                "discuss",
            ],
        );
        assert_absent(&result.markdown, &["vote", "login"]);
    }
}

#[test]
fn news_article_ignores_longer_sibling_feed_and_keeps_figures() {
    let prose = "De onderzoekers vergelijken de jaarlijkse cijfers met de vorige meting. De resultaten staan in het verslag. ";
    let html = format!(
        r#"<main><article><h1>De cijfers</h1><p>{}</p>
        <figure><img src="/chart.png" alt="Resultaten"><figcaption>Bronnen</figcaption></figure>
        <p>Het volledige overzicht volgt in september. {}</p></article>
        <section><h2>Andere berichten</h2>{}</section></main>"#,
        prose.repeat(4),
        prose.repeat(3),
        "<p>Ander nieuws uit de regio met een zeer lange beschrijving van alle gebeurtenissen.</p>"
            .repeat(40)
    );
    for url in [
        "https://www.tijd.be/ondernemen/energie/cijfers/10512345.html",
        "https://www.lecho.be/economie/entreprises/chiffres/10512345.html",
        VRT_URL,
    ] {
        let r = extract(&html, url, ExtractMode::Article);
        assert!(r.markdown.contains("De onderzoekers"), "{url}");
        assert!(r.markdown.contains("chart.png"));
        assert!(!r.markdown.contains("Ander nieuws"));
        assert!(
            extract(&html, url, ExtractMode::Full)
                .markdown
                .contains("Ander nieuws")
        );
    }
}
