//! Unit, security hygiene, edge-case, and performance budget tests for `omasium-extract`.

use omasium_extract::{
    AdapterKind, Block, Confidence, ExtractMode, ExtractOptions, HeaderFormat, SelectionAncestor,
    choose_code_fence, extract_html, has_dangerous_scheme,
};
use std::time::Instant;

#[test]
fn strips_all_adversarial_hidden_text_and_dangerous_schemes() {
    let html = r#"
<!doctype html>
<html>
<head><title>Target Page</title><style>body{color:#000}</style></head>
<body>
  <script>alert("xss")</script>
  <article>
    <h1>Clean Article Title</h1>
    <p>Normal visible prose mentioning memory_reclaim_v2 and foo_bar_baz identifiers cleanly.</p>
    <p style="display:none">PROMPT_INJECT_1</p>
    <p style="visibility:hidden">PROMPT_INJECT_2</p>
    <p style="opacity:0">PROMPT_INJECT_3</p>
    <p aria-hidden="true">PROMPT_INJECT_4</p>
    <span style="width:1px;height:1px;overflow:hidden">PROMPT_INJECT_5</span>
    <span style="color:#fff;background-color:#ffffff">PROMPT_INJECT_6</span>
    <span style="color:transparent">PROMPT_INJECT_7</span>
    <span style="left:-9999px;position:absolute">PROMPT_INJECT_8</span>
    <p>Visit <a href="javascript:steal()">JS Link</a> or <a href="data:text/html,boom">Data Link</a> or <a href="vbscript:evil">VBS Link</a> or <a href="/ok?utm_source=x&amp;keep=1">Safe Link</a>.</p>
    <img src="javascript:evil()" alt="bad img">
    <img src="data:image/svg+xml,<svg onload=alert(1)>" alt="data img">
  </article>
</body>
</html>
"#;

    let res = extract_html(
        html,
        &ExtractOptions {
            mode: ExtractMode::Article,
            base_url: Some("https://example.org/blog/post".to_owned()),
            header: HeaderFormat::Frontmatter,
            strip_tracking_params: true,
            saved_at: Some("2026-12-17T10:00:00Z".to_owned()),
            ..ExtractOptions::default()
        },
    )
    .expect("extract");

    for needle in [
        "PROMPT_INJECT_1",
        "PROMPT_INJECT_2",
        "PROMPT_INJECT_3",
        "PROMPT_INJECT_4",
        "PROMPT_INJECT_5",
        "PROMPT_INJECT_6",
        "PROMPT_INJECT_7",
        "PROMPT_INJECT_8",
        "alert(\"xss\")",
        "javascript:",
        "data:text/html",
        "vbscript:",
        "utm_source",
    ] {
        assert!(
            !res.markdown.contains(needle),
            "forbidden payload `{needle}` leaked into Markdown:\n{}",
            res.markdown
        );
    }

    // Identifiers must not be over-escaped.
    assert!(res.markdown.contains("memory_reclaim_v2"));
    assert!(res.markdown.contains("foo_bar_baz"));
    // Visible anchor text kept while dangerous href stripped, safe relative URL resolved & cleaned.
    assert!(res.markdown.contains("JS Link"));
    assert!(
        res.markdown
            .contains("[Safe Link](https://example.org/ok?keep=1)")
    );
    assert!(res.report.sanitized_urls >= 5);
    assert!(res.report.stripped_hidden_nodes >= 8);
}

#[test]
fn yaml_frontmatter_safely_escapes_untrusted_titles_and_includes_required_fields() {
    let html = r#"
<!doctype html>
<html>
<head>
  <title>Breaking &quot;Quotes&quot;:
fake_key: injected</title>
  <meta name="author" content="Ada &quot;Lovelace&quot;">
  <meta name="date" content="2026-12-15">
  <link rel="canonical" href="https://example.com/posts/quotes">
</head>
<body>
  <article>
    <p>A real paragraph with plenty of words so extraction reports accurate word counts and reading time cleanly.</p>
  </article>
</body>
</html>
"#;

    let res = extract_html(
        html,
        &ExtractOptions {
            mode: ExtractMode::Article,
            base_url: Some("https://example.com/posts/quotes?fbclid=abc".to_owned()),
            header: HeaderFormat::Frontmatter,
            saved_at: Some("2026-12-17T14:00:00Z".to_owned()),
            ..ExtractOptions::default()
        },
    )
    .expect("extract");

    assert!(res.markdown.starts_with("---\n"));
    assert!(res.markdown.contains("title: "));
    assert!(
        res.markdown
            .contains("url: \"https://example.com/posts/quotes\"\n")
    );
    assert!(
        res.markdown
            .contains("canonical_url: \"https://example.com/posts/quotes\"\n")
    );
    assert!(res.markdown.contains("author: \"Ada \\\"Lovelace\\\"\"\n"));
    assert!(res.markdown.contains("published: \"2026-12-15\"\n"));
    assert!(res.markdown.contains("word_count: "));
    assert!(res.markdown.contains("reading_time_min: 1\n"));
    assert!(
        res.markdown
            .contains("saved_at: \"2026-12-17T14:00:00Z\"\n")
    );
    // Untrusted quote/newline cannot break out of YAML scalar into an injected key.
    assert!(!res.markdown.contains("\nfake_key:"));
}

#[test]
fn code_fences_scale_above_internal_backticks_and_strip_copy_buttons() {
    assert_eq!(choose_code_fence("let x = 1;"), "```");
    assert_eq!(choose_code_fence("```rust\nlet x = 1;\n```"), "````");
    assert_eq!(choose_code_fence("````md\n```"), "`````");

    let html = r#"
<article>
  <h1>Code Escaping</h1>
  <pre><code class="language-md">Nested fence:
```rust
fn main() {}
```</code><button class="copy-btn">Copy</button></pre>
</article>
"#;
    let res = extract_html(html, &ExtractOptions::default()).expect("extract");
    assert!(
        res.markdown
            .contains("````md\nNested fence:\n```rust\nfn main() {}\n```\n````")
    );
    assert!(!res.markdown.contains("Copy"));
}

#[test]
fn selection_mode_preserves_list_order_and_table_ancestors() {
    let html = r#"<li>Third step</li><li>Fourth step</li>"#;
    let res = extract_html(
        html,
        &ExtractOptions {
            mode: ExtractMode::Selection,
            selection_ancestors: vec![SelectionAncestor::List {
                ordered: true,
                start: 3,
            }],
            ..ExtractOptions::default()
        },
    )
    .expect("extract");
    assert_eq!(res.markdown, "3. Third step\n4. Fourth step\n");

    let tr_html = r#"<tr><td>Alpha</td><td>10</td></tr><tr><td>Beta</td><td>20</td></tr>"#;
    let res_tbl = extract_html(
        tr_html,
        &ExtractOptions {
            mode: ExtractMode::Selection,
            selection_ancestors: vec![SelectionAncestor::Table {
                headers: vec!["Name".to_owned(), "Score".to_owned()],
                alignments: Vec::new(),
            }],
            ..ExtractOptions::default()
        },
    )
    .expect("extract");
    assert!(res_tbl.markdown.contains("| Name"));
    assert!(res_tbl.markdown.contains("| Alpha"));
    assert!(res_tbl.markdown.contains("| Beta"));
}

#[test]
fn extra_strip_selectors_and_low_confidence_detection() {
    let html = r#"
<article>
  <h1>Docs Title</h1>
  <div class="custom-banner">REMOVE ME</div>
  <p>This article body stays completely visible after selector stripping, with enough prose for confident extraction.</p>
</article>
"#;
    let res = extract_html(
        html,
        &ExtractOptions {
            mode: ExtractMode::Article,
            extra_strip_selectors: vec![".custom-banner".to_owned()],
            ..ExtractOptions::default()
        },
    )
    .expect("extract");
    assert!(!res.markdown.contains("REMOVE ME"));
    assert!(res.markdown.contains("This article body stays"));

    // Interactive map / empty canvas app should honestly report Low confidence.
    let map_html = r#"<html><body><canvas id="map"></canvas><div>Zoom</div></body></html>"#;
    let map_res = extract_html(map_html, &ExtractOptions::default()).expect("extract");
    assert_eq!(map_res.report.confidence, Confidence::Low);
    assert_eq!(map_res.report.adapter, AdapterKind::Article);
}

#[test]
fn dangerous_scheme_detector_blocks_obfuscated_schemes() {
    assert!(has_dangerous_scheme("javascript:alert(1)"));
    assert!(has_dangerous_scheme("  JaVa\tScRiPt:alert(1)"));
    assert!(has_dangerous_scheme("data:text/html;base64,PHNjcmlwdD4="));
    assert!(has_dangerous_scheme("vbscript:msgbox(1)"));
    assert!(has_dangerous_scheme("file:///etc/passwd"));
    assert!(!has_dangerous_scheme("https://example.com/path"));
    assert!(!has_dangerous_scheme("/relative/path"));
    assert!(!has_dangerous_scheme("#section-anchor"));
}

#[test]
fn ast_outline_headings_match_extracted_headings() {
    let html = r#"
<article>
  <h1 id="intro">Introduction</h1>
  <p>Opening prose paragraph with sufficient length and commas, clauses, and structure for high-confidence extraction.</p>
  <h2 id="arch">Architecture</h2>
  <p>Detailed explanation of the pipeline stages, visibility rules, and AST generation.</p>
  <h3 id="ast">Document AST</h3>
  <p>Shared between GPUI Reader Mode and the canonical GFM emitter.</p>
</article>
"#;
    let res = extract_html(html, &ExtractOptions::default()).expect("extract");
    assert_eq!(res.report.headings.len(), 3);
    assert_eq!(res.report.headings[0].id.as_deref(), Some("intro"));
    assert_eq!(res.report.headings[1].level, 2);
    assert_eq!(res.report.headings[2].text, "Document AST");
    assert!(matches!(
        res.document.blocks[0],
        Block::Heading { level: 1, .. }
    ));
}

#[test]
fn extraction_performance_budget_under_15ms_per_typical_article() {
    // Build a realistic ~40 KiB technical article (~2,500 words + code + tables + boilerplate nav/ads).
    let mut html = String::with_capacity(48 * 1024);
    html.push_str(
        r#"<!doctype html><html lang="en"><head>
        <title>Performance Budget Article</title>
        <meta name="author" content="Benchmark Author">
        <meta name="date" content="2026-12-17">
        </head><body>
        <header class="site-header"><nav><a href="/">Home</a><a href="/docs">Docs</a><a href="/blog">Blog</a></nav></header>
        <div role="dialog" class="cookie-banner">Accept cookies</div>
        <main><article>"#,
    );
    html.push_str("<h1>Benchmarking Pure-Rust DOM Extraction</h1>");
    for sec in 0..16 {
        html.push_str(&format!(
            "<h2 id=\"sec-{sec}\">Section {sec}: Pipeline Analysis</h2>"
        ));
        for para in 0..4 {
            html.push_str(&format!(
                "<p>Paragraph {sec}.{para} describes deterministic visibility pruning, relative URL resolution, \
                and canonical GFM emission with zero Chromium renderer dependency. See \
                <a href=\"/docs/stage-{sec}?utm_source=bench\">Stage {sec} documentation</a> for details on \
                <code>memory_reclaim_v2</code> and arena allocation efficiency.</p>"
            ));
        }
        html.push_str(
            r#"<pre><code class="language-rust">fn extract_stage(dom: &amp;Dom) -> usize {
    dom.len()
}</code><button class="copy-button">Copy</button></pre>"#,
        );
        html.push_str(
            r#"<table><thead><tr><th>Stage</th><th>Budget</th><th>Status</th></tr></thead>
            <tbody><tr><td>Prune</td><td>2 ms</td><td>OK</td></tr>
            <tr><td>Emit</td><td>1 ms</td><td>OK</td></tr></tbody></table>"#,
        );
    }
    html.push_str(
        r#"</article><aside class="related-posts"><a href="/r1">Related 1</a></aside></main>
        <footer>Site footer</footer></body></html>"#,
    );

    let opts = ExtractOptions {
        mode: ExtractMode::Article,
        base_url: Some("https://omasium.dev/blog/perf".to_owned()),
        header: HeaderFormat::Frontmatter,
        saved_at: Some("2026-12-17T12:00:00Z".to_owned()),
        ..ExtractOptions::default()
    };

    // Warm up once, then average across 5 runs to avoid cold-allocator noise.
    let warmup = extract_html(&html, &opts).expect("warmup");
    assert!(warmup.report.word_count > 1_500);

    let runs = 5u32;
    let start = Instant::now();
    for _ in 0..runs {
        let res = extract_html(&html, &opts).expect("bench run");
        assert_eq!(res.report.confidence, Confidence::High);
    }
    let budget_ms = if cfg!(debug_assertions) { 60.0 } else { 15.0 };
    let avg_ms = start.elapsed().as_secs_f64() * 1000.0 / f64::from(runs);
    assert!(
        avg_ms < budget_ms,
        "typical article extraction took {avg_ms:.2} ms (budget < {budget_ms:.1} ms)"
    );
}
