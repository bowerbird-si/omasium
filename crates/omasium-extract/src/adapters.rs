//! Stage 2: Site-shape adapters (Wikipedia, GitHub, Documentation, Forum),
//! Readability Article / SPA scorer, Full mode, and Selection Range extraction
//! (`docs/reader.md` §2 Stage 2).

use crate::ast::{
    AdapterKind, Block, Confidence, ExtractMode, ExtractOptions, Inline, ListItem,
    SelectionAncestor, TableAlign,
};
use crate::convert::{ConvertCtx, inlines_are_empty, inlines_plain_text};
use crate::dom::{Dom, NodeId, NodeKind};
use crate::metadata::collapse_ws;
use crate::prune::{PruneResult, mark_subtree_pruned};
use crate::url_hygiene::{UrlOutcome, sanitize_and_resolve_url};
use std::collections::HashMap;
use url::Url;

/// Optional page metadata discovered by a site-shape adapter (e.g. the Hacker News
/// submitter and timestamp) used to fill gaps left by `<head>` metadata harvesting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetadataHints {
    pub author: Option<String>,
    pub published: Option<String>,
}

/// Result of Stage 2 + Stage 3 content selection and AST construction.
#[derive(Default)]
pub struct Stage2Output {
    pub adapter: AdapterKind,
    pub confidence: Confidence,
    pub blocks: Vec<Block>,
    pub footnotes: Vec<crate::ast::FootnoteDefinition>,
    pub sanitized_urls: usize,
    pub extra_stripped_nodes: usize,
    pub hints: MetadataHints,
}

/// Runs Stage 2 (adapter / readability / full / selection) and Stage 3 (AST conversion).
pub fn extract_blocks(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Stage2Output {
    match options.mode {
        ExtractMode::Selection => run_selection_mode(dom, prune, options, base_url),
        ExtractMode::Full => run_full_mode(dom, prune, options, base_url),
        ExtractMode::Article => run_article_mode(dom, prune, options, base_url),
    }
}

// ---------------------------------------------------------------------------
// Full Mode
// ---------------------------------------------------------------------------

fn run_full_mode(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Stage2Output {
    // Hacker News layout tables are meaningless outside the dedicated adapter: render the
    // same structured submission + comment tree in Full mode.
    if crate::hackernews::is_hackernews_page(dom)
        && let Some(out) = crate::hackernews::extract_hackernews_page(dom, prune, options, base_url)
    {
        return out;
    }

    let body = dom.body_or_root();
    let mut ctx = ConvertCtx {
        dom,
        pruned: &prune.pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
        stripped_nodes: 0,
        footnotes: Vec::new(),
        emit_frame_notices: true,
    };
    let blocks = ctx.convert_children_to_blocks(body);
    let confidence = if blocks.is_empty() {
        Confidence::Low
    } else {
        Confidence::High
    };
    Stage2Output {
        adapter: AdapterKind::Generic,
        confidence,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: ctx.stripped_nodes,
        ..Stage2Output::default()
    }
}

// ---------------------------------------------------------------------------
// Selection Mode (marked Range inside full doc OR fragment + ancestors)
// ---------------------------------------------------------------------------

fn run_selection_mode(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Stage2Output {
    let mut ctx = ConvertCtx {
        dom,
        pruned: &prune.pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
        stripped_nodes: 0,
        footnotes: Vec::new(),
        emit_frame_notices: false,
    };

    // Path A: Marked selection nodes inside a full document (`data-omasium-selected="true"`).
    let marked: Vec<NodeId> = (0..dom.len())
        .map(NodeId)
        .filter(|&id| {
            !prune.pruned[id.0]
                && dom
                    .attr(id, "data-omasium-selected")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"))
        })
        .collect();

    if !marked.is_empty() {
        let blocks = extract_marked_selection(&mut ctx, &marked);
        return Stage2Output {
            adapter: AdapterKind::Generic,
            confidence: if blocks.is_empty() {
                Confidence::Low
            } else {
                Confidence::High
            },
            blocks,
            footnotes: ctx.footnotes,
            sanitized_urls: ctx.sanitized_urls,
            extra_stripped_nodes: ctx.stripped_nodes,
            ..Stage2Output::default()
        };
    }

    // Path B: Standalone fragment with optional explicit `options.selection_ancestors`.
    let body = dom.body_or_root();
    let blocks = if options.selection_ancestors.is_empty() {
        ctx.convert_children_to_blocks(body)
    } else {
        extract_fragment_with_ancestors(&mut ctx, body, &options.selection_ancestors)
    };

    Stage2Output {
        adapter: AdapterKind::Generic,
        confidence: if blocks.is_empty() {
            Confidence::Low
        } else {
            Confidence::High
        },
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: ctx.stripped_nodes,
        ..Stage2Output::default()
    }
}

fn extract_marked_selection(ctx: &mut ConvertCtx<'_>, marked: &[NodeId]) -> Vec<Block> {
    // Filter out marked descendants whose ancestor is already marked.
    let top_marked: Vec<NodeId> = marked
        .iter()
        .copied()
        .filter(|&id| {
            let mut cur = ctx.dom.parent(id);
            while let Some(p) = cur {
                if marked.contains(&p) {
                    return false;
                }
                cur = ctx.dom.parent(p);
            }
            true
        })
        .collect();

    // Case 1: Selected `<tr>` rows inside an ancestor `<table>` -> preserve header row!
    if top_marked.iter().all(|&id| ctx.dom.tag(id) == Some("tr"))
        && let Some(table_id) = find_ancestor_tag(ctx.dom, top_marked[0], "table")
        && let Some(table_block) = build_selection_table(ctx, table_id, &top_marked)
    {
        return vec![table_block];
    }

    // Case 2: Selected lines/spans inside an ancestor `<pre>` -> preserve code block + language!
    if let Some(pre_id) = find_ancestor_tag(ctx.dom, top_marked[0], "pre")
        && top_marked
            .iter()
            .all(|&id| is_descendant_of(ctx.dom, id, pre_id))
    {
        let lang = detect_ancestor_code_lang(ctx.dom, pre_id);
        let mut lines = Vec::new();
        for &id in &top_marked {
            let txt = ctx.dom.text_content(id, Some(ctx.pruned));
            let trimmed = txt.trim_end_matches('\n');
            if !trimmed.is_empty() {
                lines.push(trimmed.to_owned());
            }
        }
        if !lines.is_empty() {
            return vec![Block::CodeBlock {
                language: lang,
                code: lines.join("\n"),
            }];
        }
    }

    // Case 3: Selected `<li>` items inside an ancestor `<ul>`/`<ol>` -> preserve list type & start!
    if top_marked.iter().all(|&id| ctx.dom.tag(id) == Some("li"))
        && let Some(list_id) = find_ancestor_tag(ctx.dom, top_marked[0], "ol")
            .or_else(|| find_ancestor_tag(ctx.dom, top_marked[0], "ul"))
    {
        let ordered = ctx.dom.tag(list_id) == Some("ol");
        let base_start = ctx
            .dom
            .attr(list_id, "start")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(1);
        let first_offset = ctx
            .dom
            .children(list_id)
            .iter()
            .filter(|&&c| ctx.dom.tag(c) == Some("li"))
            .position(|&c| c == top_marked[0])
            .unwrap_or(0) as u64;
        let mut items = Vec::new();
        for &li in &top_marked {
            let blocks = ctx.convert_children_to_blocks(li);
            if !blocks.is_empty() {
                items.push(ListItem {
                    checked: None,
                    blocks,
                });
            }
        }
        if !items.is_empty() {
            return vec![Block::List {
                ordered,
                start: if ordered {
                    base_start + first_offset
                } else {
                    1
                },
                items,
            }];
        }
    }

    // Default: convert top-level marked nodes and preserve enclosing `<blockquote>` if shared.
    let mut blocks = Vec::new();
    for &id in &top_marked {
        blocks.extend(ctx.convert_node_to_blocks(id));
    }
    if !blocks.is_empty()
        && let Some(bq) = find_ancestor_tag(ctx.dom, top_marked[0], "blockquote")
        && top_marked
            .iter()
            .all(|&id| is_descendant_of(ctx.dom, id, bq))
    {
        return vec![Block::BlockQuote(blocks)];
    }
    blocks
}

fn build_selection_table(
    ctx: &mut ConvertCtx<'_>,
    table_id: NodeId,
    selected_rows: &[NodeId],
) -> Option<Block> {
    let all_rows = ctx.collect_direct_table_rows(table_id);
    let mut headers: Vec<Vec<Inline>> = Vec::new();
    let mut max_cols = 0usize;

    // Harvest header row from `<thead>` or first `<th>` row if not already selected.
    if let Some(&first_row) = all_rows.first() {
        let first_cells = ctx.collect_row_cells(first_row);
        let is_header = first_cells.iter().all(|&c| ctx.dom.tag(c) == Some("th"))
            || ctx.dom.parent(first_row).and_then(|p| ctx.dom.tag(p)) == Some("thead");
        if is_header && !selected_rows.contains(&first_row) {
            for cell in first_cells {
                headers.push(ctx.convert_children_to_inlines(cell));
            }
            max_cols = max_cols.max(headers.len());
        }
    }

    let mut body_rows = Vec::new();
    for &row_id in selected_rows {
        let cells = ctx.collect_row_cells(row_id);
        let mut parsed_row = Vec::with_capacity(cells.len());
        for cell in cells {
            parsed_row.push(ctx.convert_children_to_inlines(cell));
        }
        max_cols = max_cols.max(parsed_row.len());
        if !parsed_row.is_empty() {
            body_rows.push(parsed_row);
        }
    }

    if body_rows.is_empty() || max_cols == 0 {
        return None;
    }

    if headers.is_empty() {
        headers = body_rows.remove(0);
    }
    headers.resize(max_cols, Vec::new());
    for row in &mut body_rows {
        row.resize(max_cols, Vec::new());
    }

    Some(Block::Table {
        headers,
        alignments: vec![TableAlign::None; max_cols],
        rows: body_rows,
    })
}

fn extract_fragment_with_ancestors(
    ctx: &mut ConvertCtx<'_>,
    body: NodeId,
    ancestors: &[SelectionAncestor],
) -> Vec<Block> {
    // Innermost ancestor drives how the raw fragment is interpreted.
    let innermost = ancestors.last().expect("non-empty ancestors");
    let mut blocks = match innermost {
        SelectionAncestor::CodeBlock { language } => {
            let raw = ctx.dom.text_content(body, Some(ctx.pruned));
            let code = raw
                .replace("\r\n", "\n")
                .strip_prefix('\n')
                .unwrap_or(&raw)
                .trim_end_matches('\n')
                .to_owned();
            if code.trim().is_empty() {
                Vec::new()
            } else {
                vec![Block::CodeBlock {
                    language: language.clone(),
                    code,
                }]
            }
        }
        SelectionAncestor::Table {
            headers,
            alignments,
        } => {
            let mut rows = Vec::new();
            let mut max_cols = headers.len();
            // Collect all `<tr>` anywhere in the fragment (html5ever may unwrap or wrap tbody).
            let tr_nodes: Vec<NodeId> = (0..ctx.dom.len())
                .map(NodeId)
                .filter(|&id| !ctx.is_pruned(id) && ctx.dom.tag(id) == Some("tr"))
                .collect();
            for tr in tr_nodes {
                let cells = ctx.collect_row_cells(tr);
                let mut parsed = Vec::with_capacity(cells.len());
                for cell in cells {
                    parsed.push(ctx.convert_children_to_inlines(cell));
                }
                max_cols = max_cols.max(parsed.len());
                if !parsed.is_empty() {
                    rows.push(parsed);
                }
            }
            if max_cols == 0 {
                ctx.convert_children_to_blocks(body)
            } else {
                let mut header_inlines: Vec<Vec<Inline>> = headers
                    .iter()
                    .map(|h| vec![Inline::Text(h.clone())])
                    .collect();
                header_inlines.resize(max_cols, Vec::new());
                for r in &mut rows {
                    r.resize(max_cols, Vec::new());
                }
                let mut aligns = alignments.clone();
                aligns.resize(max_cols, TableAlign::None);
                vec![Block::Table {
                    headers: header_inlines,
                    alignments: aligns,
                    rows,
                }]
            }
        }
        SelectionAncestor::List { ordered, start } => {
            let li_nodes: Vec<NodeId> = (0..ctx.dom.len())
                .map(NodeId)
                .filter(|&id| !ctx.is_pruned(id) && ctx.dom.tag(id) == Some("li"))
                .collect();
            if li_nodes.is_empty() {
                ctx.convert_children_to_blocks(body)
            } else {
                let items = li_nodes
                    .into_iter()
                    .map(|li| ListItem {
                        checked: None,
                        blocks: ctx.convert_children_to_blocks(li),
                    })
                    .filter(|item| !item.blocks.is_empty())
                    .collect();
                vec![Block::List {
                    ordered: *ordered,
                    start: *start,
                    items,
                }]
            }
        }
        SelectionAncestor::BlockQuote => {
            let inner = ctx.convert_children_to_blocks(body);
            if inner.is_empty() {
                Vec::new()
            } else {
                vec![Block::BlockQuote(inner)]
            }
        }
    };

    // Apply any outer wrapping ancestors (such as BlockQuote around CodeBlock/List).
    for anc in ancestors[..ancestors.len().saturating_sub(1)].iter().rev() {
        if matches!(anc, SelectionAncestor::BlockQuote) && !blocks.is_empty() {
            blocks = vec![Block::BlockQuote(blocks)];
        }
    }
    blocks
}

fn find_ancestor_tag(dom: &Dom, id: NodeId, tag: &str) -> Option<NodeId> {
    let mut cur = dom.parent(id);
    while let Some(p) = cur {
        if dom.tag(p) == Some(tag) {
            return Some(p);
        }
        cur = dom.parent(p);
    }
    None
}

fn is_descendant_of(dom: &Dom, id: NodeId, ancestor: NodeId) -> bool {
    let mut cur = Some(id);
    while let Some(n) = cur {
        if n == ancestor {
            return true;
        }
        cur = dom.parent(n);
    }
    false
}

fn detect_ancestor_code_lang(dom: &Dom, pre_id: NodeId) -> Option<String> {
    let mut nodes = vec![pre_id];
    for &c in dom.children(pre_id) {
        if dom.tag(c) == Some("code") {
            nodes.push(c);
        }
    }
    for nid in nodes {
        if let Some(l) = dom
            .attr(nid, "data-lang")
            .or_else(|| dom.attr(nid, "data-language"))
        {
            let t = l.trim().to_ascii_lowercase();
            if !t.is_empty() {
                return Some(t);
            }
        }
        if let Some(cls) = dom.attr(nid, "class") {
            for tok in cls.split_whitespace() {
                if let Some(rest) = tok
                    .strip_prefix("language-")
                    .or_else(|| tok.strip_prefix("lang-"))
                {
                    let clean = rest.trim().to_ascii_lowercase();
                    if !clean.is_empty() {
                        return Some(clean);
                    }
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Article Mode: Site-shape Adapters + Readability Scorer
// ---------------------------------------------------------------------------

fn run_article_mode(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Stage2Output {
    // 1. Wikipedia / MediaWiki encyclopedia adapter.
    if is_wikipedia_page(dom, base_url)
        && let Some(out) = extract_wikipedia_page(dom, prune, options, base_url)
    {
        return out;
    }

    // 2. GitHub / Code Forge PR / Issue / Diff adapter.
    if is_github_page(dom, base_url)
        && let Some(out) = extract_github_page(dom, prune, options, base_url)
    {
        return out;
    }

    // 3a. Dedicated Hacker News item adapter (submission header + nested comment tree).
    if crate::hackernews::is_hackernews_page(dom)
        && let Some(out) = crate::hackernews::extract_hackernews_page(dom, prune, options, base_url)
    {
        return out;
    }

    // 3b. Generic forum threaded discussion adapter.
    if is_forum_page(dom, base_url)
        && let Some(out) = extract_forum_page(dom, prune, options, base_url)
    {
        return out;
    }

    // 4. Technical documentation (Rustdoc / MDN / Docusaurus / Sphinx / VitePress) adapter.
    if is_documentation_page(dom, base_url)
        && let Some(out) = extract_documentation_page(dom, prune, options, base_url)
    {
        return out;
    }

    // 5. General Readability Article / Blog / SPA scorer.
    extract_general_article(dom, prune, options, base_url)
}

// ---------------------------------------------------------------------------
// Adapter 0: Wikipedia / MediaWiki
// ---------------------------------------------------------------------------

fn is_wikipedia_page(dom: &Dom, base_url: Option<&Url>) -> bool {
    let host_match = base_url.and_then(Url::host_str).is_some_and(|h| {
        let lower = h.to_ascii_lowercase();
        lower == "wikipedia.org"
            || lower.ends_with(".wikipedia.org")
            || lower.ends_with(".wiktionary.org")
            || lower.ends_with(".wikibooks.org")
            || lower.ends_with(".wikisource.org")
            || lower.ends_with(".wikiversity.org")
            || lower.ends_with(".wikivoyage.org")
            || lower.ends_with(".wikiquote.org")
            || lower.ends_with(".mediawiki.org")
    });
    if host_match {
        return true;
    }
    (0..dom.len()).map(NodeId).any(|id| {
        dom.id_attr(id) == Some("mw-content-text")
            || dom.has_class(id, "mw-parser-output")
            || dom.has_class(id, "mw-body-content")
            || (dom.tag(id) == Some("meta")
                && dom
                    .attr(id, "name")
                    .is_some_and(|n| n.eq_ignore_ascii_case("generator"))
                && dom
                    .attr(id, "content")
                    .is_some_and(|c| c.to_ascii_lowercase().contains("mediawiki")))
    })
}

fn is_protected_wiki_container(dom: &Dom, id: NodeId) -> bool {
    matches!(dom.tag(id), Some("html" | "body" | "main" | "article"))
        || matches!(
            dom.id_attr(id),
            Some("mw-content-text" | "bodyContent" | "content" | "firstHeading")
        )
        || dom.has_class(id, "mw-parser-output")
        || dom.has_class(id, "mw-body-content")
        || dom.has_class(id, "mw-first-heading")
}

fn is_wikipedia_chrome(dom: &Dom, id: NodeId, pruned: &[bool]) -> bool {
    if is_protected_wiki_container(dom, id) {
        return false;
    }

    if let Some(id_attr) = dom.id_attr(id)
        && matches!(
            id_attr,
            "toc"
                | "siteSub"
                | "contentSub"
                | "contentSub2"
                | "catlinks"
                | "jump-to-nav"
                | "mw-navigation"
                | "mw-head"
                | "mw-panel"
                | "mw-page-base"
                | "mw-head-base"
                | "footer"
                | "vector-toc"
                | "vector-main-menu-dropdown"
                | "p-lang-btn"
                | "coordinates"
                | "centralNotice"
                | "siteNotice"
                | "mw-data-after-content"
        )
    {
        return true;
    }

    if let Some(role) = dom.attr(id, "role") {
        let r = role.to_ascii_lowercase();
        if matches!(
            r.as_str(),
            "navigation" | "banner" | "contentinfo" | "search" | "dialog" | "alertdialog"
        ) {
            return true;
        }
    }

    let tag = dom.tag(id).unwrap_or("");
    if matches!(tag, "nav" | "footer" | "aside" | "form") {
        return true;
    }

    const WIKI_CHROME_CLASSES: &[&str] = &[
        "mw-editsection",
        "mw-editsection-bracket",
        "mw-editsection-visualeditor",
        "mw-editsection-divider",
        "mw-jump-link",
        "mw-indicators",
        "mw-empty-elt",
        "mw-footer",
        "mw-footer-container",
        "mw-navigation",
        "mw-cite-backlink",
        "mw-collapsible-toggle",
        "mw-kartographer-map",
        "vector-header",
        "vector-header-container",
        "vector-sticky-header",
        "vector-page-toolbar",
        "vector-page-toolbar-container",
        "vector-column-start",
        "vector-column-end",
        "vector-toc",
        "vector-toc-landmark",
        "vector-main-menu",
        "vector-main-menu-landmark",
        "vector-page-titlebar-toc",
        "vector-pinnable-header",
        "vector-sitenotice-container",
        "vector-body-before-content",
        "navbox",
        "navbox-styles",
        "navbox-inner",
        "vertical-navbox",
        "sistersitebox",
        "side-box",
        "side-box-right",
        "side-box-flex",
        "portalbox",
        "barbox",
        "metadata",
        "ambox",
        "tmbox",
        "ombox",
        "cmbox",
        "imbox",
        "fmbox",
        "mbox-small",
        "hatnote",
        "dablink",
        "rellink",
        "shortdescription",
        "catlinks",
        "printfooter",
        "noprint",
        "reference-accessdate",
        "Inline-Template",
        "Template-Fact",
        "asbox",
        "authority-control",
        "infobox",
        "infobox_v2",
        "infobox_v3",
        "sidebar",
        "biota",
        "magnify",
        "toc",
    ];

    if let Some(cls) = dom.attr(id, "class")
        && cls
            .split_whitespace()
            .any(|tok| WIKI_CHROME_CLASSES.contains(&tok))
    {
        return true;
    }

    if matches!(tag, "sup" | "span") {
        let text = collapse_ws(&dom.text_content(id, Some(pruned))).to_ascii_lowercase();
        if matches!(
            text.as_str(),
            "[edit]"
                | "[citation needed]"
                | "[clarification needed]"
                | "[verification needed]"
                | "[better source needed]"
                | "[needs update]"
                | "[who?]"
                | "[when?]"
                | "[where?]"
                | "[why?]"
                | "[original research?]"
                | "[dead link]"
                | "[failed verification]"
        ) {
            return true;
        }
    }

    false
}

fn find_wikipedia_content_root(dom: &Dom, pruned: &[bool]) -> Option<NodeId> {
    if let Some(content_text) = (0..dom.len())
        .map(NodeId)
        .find(|&id| !pruned[id.0] && dom.id_attr(id) == Some("mw-content-text"))
    {
        if let Some(parser_out) =
            find_descendant_class(dom, content_text, pruned, "mw-parser-output")
        {
            return Some(parser_out);
        }
        return Some(content_text);
    }

    let best_parser_out = (0..dom.len())
        .map(NodeId)
        .filter(|&id| !pruned[id.0] && dom.has_class(id, "mw-parser-output"))
        .max_by_key(|&id| dom.text_content(id, Some(pruned)).trim().len());
    if best_parser_out.is_some() {
        return best_parser_out;
    }

    (0..dom.len())
        .map(NodeId)
        .find(|&id| !pruned[id.0] && dom.id_attr(id) == Some("bodyContent"))
        .or_else(|| {
            dom.find_first_tag(dom.body_or_root(), "main")
                .filter(|&id| !pruned[id.0])
        })
        .or_else(|| {
            dom.find_first_tag(dom.body_or_root(), "article")
                .filter(|&id| !pruned[id.0])
        })
}

fn extract_wikipedia_page(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Option<Stage2Output> {
    let mut local_pruned = prune.pruned.clone();
    let mut extra_stripped = 0usize;

    for idx in 0..dom.len() {
        let id = NodeId(idx);
        if local_pruned[idx] {
            continue;
        }
        if is_wikipedia_chrome(dom, id, &local_pruned) {
            mark_subtree_pruned(dom, id, &mut local_pruned, &mut extra_stripped);
        }
    }

    let content_root = find_wikipedia_content_root(dom, &local_pruned)?;

    let mut ctx = ConvertCtx {
        dom,
        pruned: &local_pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
        stripped_nodes: 0,
        footnotes: Vec::new(),
        emit_frame_notices: false,
    };

    let mut blocks = Vec::new();

    if let Some(first_heading) = (0..dom.len()).map(NodeId).find(|&id| {
        !local_pruned[id.0]
            && (dom.id_attr(id) == Some("firstHeading") || dom.has_class(id, "mw-first-heading"))
    }) && !is_descendant_of(dom, first_heading, content_root)
    {
        let title_inlines = ctx.convert_children_to_inlines(first_heading);
        if !inlines_are_empty(&title_inlines) {
            blocks.push(Block::Heading {
                level: 1,
                id: Some("firstHeading".to_owned()),
                content: title_inlines,
            });
        }
    }

    blocks.extend(ctx.convert_children_to_blocks(content_root));

    prune_empty_section_headings(&mut blocks, &mut extra_stripped);
    post_process_blocks(&mut blocks, &mut extra_stripped, false);

    if blocks.is_empty() {
        return None;
    }

    let total_words: usize = blocks.iter().map(block_word_count).sum();
    let confidence = if total_words >= 25 {
        Confidence::High
    } else if total_words >= 8 {
        Confidence::Medium
    } else {
        Confidence::Low
    };

    Some(Stage2Output {
        adapter: AdapterKind::Wikipedia,
        confidence,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: extra_stripped + ctx.stripped_nodes,
        ..Stage2Output::default()
    })
}

fn prune_empty_section_headings(blocks: &mut Vec<Block>, stripped: &mut usize) {
    loop {
        let mut to_remove = vec![false; blocks.len()];
        let mut any = false;
        for i in 0..blocks.len() {
            if let Block::Heading { level, .. } = &blocks[i]
                && *level >= 2
            {
                let next_is_empty_boundary = match blocks.get(i + 1) {
                    None => true,
                    Some(Block::Heading {
                        level: next_level, ..
                    }) => *next_level <= *level,
                    Some(_) => false,
                };
                if next_is_empty_boundary {
                    to_remove[i] = true;
                    any = true;
                }
            }
        }
        if !any {
            break;
        }
        let mut idx = 0usize;
        blocks.retain(|_| {
            let keep = !to_remove[idx];
            if !keep {
                *stripped += 1;
            }
            idx += 1;
            keep
        });
    }
}

// ---------------------------------------------------------------------------
// Adapter 1: GitHub / Forge PR, Issue & Diff
// ---------------------------------------------------------------------------

fn is_github_page(dom: &Dom, base_url: Option<&Url>) -> bool {
    let host_match = base_url.and_then(Url::host_str).is_some_and(|h| {
        let lower = h.to_ascii_lowercase();
        lower == "github.com"
            || lower.ends_with(".github.com")
            || lower == "gitlab.com"
            || lower == "codeberg.org"
    });
    let dom_match = (0..dom.len()).map(NodeId).any(|id| {
        dom.has_class(id, "gh-header-title")
            || dom.has_class(id, "timeline-comment")
            || dom.has_class(id, "diff-table")
            || dom.has_class(id, "js-comment-body")
    });
    host_match || dom_match
}

fn extract_github_page(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Option<Stage2Output> {
    let mut local_pruned = prune.pruned.clone();
    let mut extra_stripped = 0usize;

    // Strip GitHub UI chrome, reaction pickers, file tree sidebars, and line-number gutters.
    for idx in 0..dom.len() {
        let id = NodeId(idx);
        if local_pruned[idx] {
            continue;
        }
        let is_chrome = dom.has_class(id, "AppHeader")
            || dom.has_class(id, "Header")
            || dom.has_class(id, "reaction-summary")
            || dom.has_class(id, "comment-reactions")
            || dom.has_class(id, "timeline-comment-actions")
            || dom.has_class(id, "file-tree")
            || dom.has_class(id, "Layout-sidebar")
            || dom.has_class(id, "gh-header-actions")
            || dom.has_class(id, "blob-num")
            || dom.has_class(id, "js-line-number")
            || matches!(dom.tag(id), Some("nav" | "footer"));
        if is_chrome {
            mark_subtree_pruned(dom, id, &mut local_pruned, &mut extra_stripped);
        }
    }

    let mut ctx = ConvertCtx {
        dom,
        pruned: &local_pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
        stripped_nodes: 0,
        footnotes: Vec::new(),
        emit_frame_notices: false,
    };

    let mut blocks = Vec::new();

    // 1. PR / Issue header title.
    if let Some(title_node) = (0..dom.len()).map(NodeId).find(|&id| {
        !local_pruned[id.0]
            && (dom.has_class(id, "gh-header-title") || dom.has_class(id, "js-issue-title"))
    }) {
        let title_inlines = ctx.convert_children_to_inlines(title_node);
        if !inlines_are_empty(&title_inlines) {
            blocks.push(Block::Heading {
                level: 1,
                id: None,
                content: title_inlines,
            });
        }
    }

    // 1b. React issue view (2024+): `<bdi data-testid="issue-title">` inside the page header.
    if blocks.is_empty()
        && let Some(title_node) = (0..dom.len())
            .map(NodeId)
            .find(|&id| !local_pruned[id.0] && dom.attr(id, "data-testid") == Some("issue-title"))
    {
        let title_text = collapse_ws(&dom.text_content(title_node, Some(&local_pruned)));
        if !title_text.is_empty() {
            blocks.push(Block::Heading {
                level: 1,
                id: None,
                content: vec![Inline::Text(title_text)],
            });
        }
    }

    // 2. PR / Issue status & meta line.
    if let Some(meta_node) = (0..dom.len())
        .map(NodeId)
        .find(|&id| !local_pruned[id.0] && dom.has_class(id, "gh-header-meta"))
    {
        let meta_text = collapse_ws(&dom.text_content(meta_node, Some(&local_pruned)));
        if !meta_text.is_empty() {
            blocks.push(Block::Paragraph(vec![Inline::Emphasis(vec![
                Inline::Text(meta_text),
            ])]));
        }
    }

    // 3. Description and review/timeline comments.
    let comment_containers: Vec<NodeId> = (0..dom.len())
        .map(NodeId)
        .filter(|&id| {
            !local_pruned[id.0]
                && (dom.has_class(id, "timeline-comment") || dom.has_class(id, "review-comment"))
        })
        .collect();

    for (c_idx, cid) in comment_containers.iter().copied().enumerate() {
        let author = find_descendant_class(dom, cid, &local_pruned, "author")
            .map(|a| collapse_ws(&dom.text_content(a, Some(&local_pruned))))
            .filter(|s| !s.is_empty());
        let body_node = find_descendant_class(dom, cid, &local_pruned, "comment-body")
            .or_else(|| find_descendant_class(dom, cid, &local_pruned, "js-comment-body"));

        if let Some(body) = body_node {
            let body_blocks = ctx.convert_children_to_blocks(body);
            if !body_blocks.is_empty() {
                if let Some(auth) = author {
                    let heading_label = if c_idx == 0 {
                        format!("Description ({auth})")
                    } else {
                        format!("Comment by {auth}")
                    };
                    blocks.push(Block::Heading {
                        level: 2,
                        id: None,
                        content: vec![Inline::Text(heading_label)],
                    });
                }
                blocks.extend(body_blocks);
            }
        }
    }

    // 3b. React issue view comments: `[data-testid="markdown-body"]` bodies whose author is
    //     the nearest `a[data-testid="avatar-link"]` in the enclosing comment container.
    if comment_containers.is_empty() {
        let react_bodies: Vec<NodeId> = (0..dom.len())
            .map(NodeId)
            .filter(|&id| {
                !local_pruned[id.0] && dom.attr(id, "data-testid") == Some("markdown-body")
            })
            .collect();
        for (c_idx, body) in react_bodies.into_iter().enumerate() {
            let body_blocks = ctx.convert_children_to_blocks(body);
            if body_blocks.is_empty() {
                continue;
            }
            if let Some(auth) = find_react_comment_author(dom, body, &local_pruned) {
                let heading_label = if c_idx == 0 {
                    format!("Description ({auth})")
                } else {
                    format!("Comment by {auth}")
                };
                blocks.push(Block::Heading {
                    level: 2,
                    id: None,
                    content: vec![Inline::Text(heading_label)],
                });
            }
            blocks.extend(body_blocks);
        }
    }

    // 4. File diffs (`.file` / `[data-path]` + `.diff-table`).
    let diff_files: Vec<NodeId> = (0..dom.len())
        .map(NodeId)
        .filter(|&id| {
            !local_pruned[id.0]
                && (dom.has_class(id, "file") || dom.has_attr(id, "data-path"))
                && find_descendant_class(dom, id, &local_pruned, "diff-table").is_some()
        })
        .collect();

    if !diff_files.is_empty() {
        blocks.push(Block::Heading {
            level: 2,
            id: None,
            content: vec![Inline::Text("Diff".to_owned())],
        });
        for file_node in diff_files {
            let path = dom
                .attr(file_node, "data-path")
                .map(str::to_owned)
                .or_else(|| {
                    find_descendant_class(dom, file_node, &local_pruned, "file-info")
                        .map(|n| collapse_ws(&dom.text_content(n, Some(&local_pruned))))
                })
                .unwrap_or_else(|| "file".to_owned());
            if let Some(diff_table) =
                find_descendant_class(dom, file_node, &local_pruned, "diff-table")
                && let Some(diff_code) = extract_github_diff_table(dom, diff_table, &local_pruned)
            {
                blocks.push(Block::Heading {
                    level: 3,
                    id: None,
                    content: vec![Inline::Code(path)],
                });
                blocks.push(Block::CodeBlock {
                    language: Some("diff".to_owned()),
                    code: diff_code,
                });
            }
        }
    }

    // Fallback for GitHub README / markdown blob pages without timeline/diff.
    if blocks.is_empty()
        && let Some(md_body) = (0..dom.len())
            .map(NodeId)
            .find(|&id| !local_pruned[id.0] && dom.has_class(id, "markdown-body"))
    {
        blocks = ctx.convert_children_to_blocks(md_body);
    }

    if blocks.is_empty() {
        return None;
    }

    post_process_blocks(&mut blocks, &mut extra_stripped, false);

    Some(Stage2Output {
        adapter: AdapterKind::GitHub,
        confidence: Confidence::High,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: extra_stripped + ctx.stripped_nodes,
        ..Stage2Output::default()
    })
}

fn find_react_comment_author(dom: &Dom, body: NodeId, pruned: &[bool]) -> Option<String> {
    let mut cur = dom.parent(body);
    for _ in 0..10 {
        let anc = cur?;
        let mut stack = vec![anc];
        while let Some(n) = stack.pop() {
            if pruned[n.0] || n == body {
                continue;
            }
            if dom.tag(n) == Some("a")
                && matches!(
                    dom.attr(n, "data-testid"),
                    Some("avatar-link" | "issue-body-header-author")
                )
            {
                let name = collapse_ws(&dom.text_content(n, Some(pruned)));
                if !name.is_empty() {
                    return Some(name);
                }
            }
            stack.extend(dom.children(n).iter().rev().copied());
        }
        cur = dom.parent(anc);
    }
    None
}

fn extract_github_diff_table(dom: &Dom, table_id: NodeId, pruned: &[bool]) -> Option<String> {
    let mut lines = Vec::new();
    let mut stack = vec![table_id];
    let mut rows = Vec::new();
    while let Some(nid) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        if dom.tag(nid) == Some("tr") {
            rows.push(nid);
            continue;
        }
        for &c in dom.children(nid).iter().rev() {
            stack.push(c);
        }
    }

    for tr in rows {
        for &cell in dom.children(tr) {
            if pruned[cell.0] || !matches!(dom.tag(cell), Some("td" | "th")) {
                continue;
            }
            if dom.has_class(cell, "blob-num") || dom.has_class(cell, "js-line-number") {
                continue;
            }
            if dom.has_class(cell, "blob-code-hunk") {
                let text = collapse_ws(&dom.text_content(cell, Some(pruned)));
                if !text.is_empty() {
                    lines.push(text);
                }
            } else if dom.has_class(cell, "blob-code")
                || dom.has_class(cell, "blob-code-addition")
                || dom.has_class(cell, "blob-code-deletion")
                || dom.has_class(cell, "blob-code-context")
            {
                let raw = dom.text_content(cell, Some(pruned));
                let clean_line = raw.trim_matches('\n').trim_matches('\r');
                if dom.has_class(cell, "blob-code-addition") {
                    if clean_line.starts_with('+') {
                        lines.push(clean_line.to_owned());
                    } else {
                        lines.push(format!("+{clean_line}"));
                    }
                } else if dom.has_class(cell, "blob-code-deletion") {
                    if clean_line.starts_with('-') {
                        lines.push(clean_line.to_owned());
                    } else {
                        lines.push(format!("-{clean_line}"));
                    }
                } else if dom.has_class(cell, "blob-code-context") {
                    lines.push(format!(" {clean_line}"));
                } else {
                    lines.push(clean_line.to_owned());
                }
            }
        }
    }

    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}

// ---------------------------------------------------------------------------
// Adapter 2: Technical Documentation (Rustdoc / MDN / Docusaurus / Sphinx)
// ---------------------------------------------------------------------------

fn is_documentation_page(dom: &Dom, base_url: Option<&Url>) -> bool {
    let host_match = base_url.and_then(Url::host_str).is_some_and(|h| {
        let lower = h.to_ascii_lowercase();
        lower == "docs.rs"
            || lower == "doc.rust-lang.org"
            || lower == "developer.mozilla.org"
            || lower == "doc.qt.io"
            || lower.starts_with("docs.")
    });
    let dom_match = (0..dom.len()).map(NodeId).any(|id| {
        dom.has_class(id, "rustdoc")
            || dom.has_class(id, "item-decl")
            || dom.has_class(id, "theme-doc-markdown")
            || dom.has_class(id, "main-page-content")
            || dom.has_class(id, "rst-content")
            || dom.has_class(id, "vp-doc")
    });
    host_match || dom_match
}

fn extract_documentation_page(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Option<Stage2Output> {
    let mut local_pruned = prune.pruned.clone();
    let mut extra_stripped = 0usize;

    for idx in 0..dom.len() {
        let id = NodeId(idx);
        if local_pruned[idx] {
            continue;
        }
        let tag = dom.tag(id).unwrap_or("");
        let is_admonition = dom.attr(id, "class").is_some_and(|c| {
            let l = c.to_ascii_lowercase();
            l.contains("admonition")
                || l.contains("notecard")
                || l.contains("callout")
                || l.contains("markdown-alert")
        });
        let is_doc_chrome = !is_admonition
            && (matches!(tag, "nav" | "footer")
                || (tag == "aside")
                || dom.has_class(id, "sidebar")
                || dom.has_class(id, "rustdoc-topbar")
                || dom.has_class(id, "theme-doc-sidebar-container")
                || dom.has_class(id, "table-of-contents")
                || dom.has_class(id, "toc")
                || dom.has_class(id, "on-this-page")
                || dom.has_class(id, "src-link")
                || dom.has_class(id, "edit-this-page")
                || dom.has_class(id, "breadcrumb")
                || dom.has_class(id, "breadcrumbs")
                || dom.has_class(id, "pagination-nav"));
        if is_doc_chrome {
            mark_subtree_pruned(dom, id, &mut local_pruned, &mut extra_stripped);
        }
    }

    let content_root = (0..dom.len())
        .map(NodeId)
        .find(|&id| {
            !local_pruned[id.0]
                && (dom.id_attr(id) == Some("main-content")
                    || dom.has_class(id, "theme-doc-markdown")
                    || dom.has_class(id, "main-page-content")
                    || dom.has_class(id, "rst-content")
                    || dom.has_class(id, "vp-doc"))
        })
        .or_else(|| {
            dom.find_first_tag(dom.body_or_root(), "main")
                .filter(|&id| !local_pruned[id.0])
        })
        .or_else(|| {
            dom.find_first_tag(dom.body_or_root(), "article")
                .filter(|&id| !local_pruned[id.0])
        })?;

    let mut ctx = ConvertCtx {
        dom,
        pruned: &local_pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
        stripped_nodes: 0,
        footnotes: Vec::new(),
        emit_frame_notices: false,
    };
    let mut blocks = ctx.convert_children_to_blocks(content_root);
    if blocks.is_empty() {
        return None;
    }

    post_process_blocks(&mut blocks, &mut extra_stripped, false);

    Some(Stage2Output {
        adapter: AdapterKind::Documentation,
        confidence: Confidence::High,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: extra_stripped + ctx.stripped_nodes,
        ..Stage2Output::default()
    })
}

// ---------------------------------------------------------------------------
// Adapter 3: Threaded Forum / Hacker News
// ---------------------------------------------------------------------------

fn is_forum_page(dom: &Dom, base_url: Option<&Url>) -> bool {
    let host_match = base_url.and_then(Url::host_str).is_some_and(|h| {
        let lower = h.to_ascii_lowercase();
        lower == "news.ycombinator.com"
            || lower == "lobste.rs"
            || lower == "old.reddit.com"
            || lower == "www.reddit.com"
    });
    let dom_match = (0..dom.len()).map(NodeId).any(|id| {
        (dom.has_class(id, "athing") && dom.has_class(id, "comtr"))
            || dom.has_class(id, "comment-tree")
            || dom.has_class(id, "fatitem")
    });
    host_match || dom_match
}

fn extract_forum_page(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Option<Stage2Output> {
    let mut ctx = ConvertCtx {
        dom,
        pruned: &prune.pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
        stripped_nodes: 0,
        footnotes: Vec::new(),
        emit_frame_notices: false,
    };

    let mut blocks = Vec::new();

    // 1. HN / Forum submission header (`.fatitem`).
    if let Some(fatitem) = (0..dom.len())
        .map(NodeId)
        .find(|&id| !prune.pruned[id.0] && dom.has_class(id, "fatitem"))
    {
        if let Some(titleline) = find_descendant_class(dom, fatitem, &prune.pruned, "titleline") {
            let link_node = dom.find_first_tag(titleline, "a");
            if let Some(a) = link_node {
                let title_text = collapse_ws(&dom.text_content(a, Some(&prune.pruned)));
                if !title_text.is_empty() {
                    blocks.push(Block::Heading {
                        level: 1,
                        id: None,
                        content: vec![Inline::Text(title_text)],
                    });
                }
                if let Some(raw_href) = dom.attr(a, "href")
                    && let UrlOutcome::Safe(href) =
                        sanitize_and_resolve_url(raw_href, base_url, options.strip_tracking_params)
                {
                    blocks.push(Block::Paragraph(vec![
                        Inline::Strong(vec![Inline::Text("Link:".to_owned())]),
                        Inline::Text(" ".to_owned()),
                        Inline::Link {
                            href: href.clone(),
                            title: None,
                            content: vec![Inline::Text(href)],
                        },
                    ]));
                }
            }
        }
        if let Some(subtext) = find_descendant_class(dom, fatitem, &prune.pruned, "subtext") {
            let score = find_descendant_class(dom, subtext, &prune.pruned, "score")
                .map(|n| collapse_ws(&dom.text_content(n, Some(&prune.pruned))));
            let user = find_descendant_class(dom, subtext, &prune.pruned, "hnuser")
                .map(|n| collapse_ws(&dom.text_content(n, Some(&prune.pruned))));
            let age = find_descendant_class(dom, subtext, &prune.pruned, "age")
                .map(|n| collapse_ws(&dom.text_content(n, Some(&prune.pruned))));
            let mut parts = Vec::new();
            if let Some(s) = score.filter(|x| !x.is_empty()) {
                parts.push(s);
            }
            if let Some(u) = user.filter(|x| !x.is_empty()) {
                parts.push(format!("by {u}"));
            }
            if let Some(a) = age.filter(|x| !x.is_empty()) {
                parts.push(a);
            }
            if !parts.is_empty() {
                blocks.push(Block::Paragraph(vec![Inline::Emphasis(vec![
                    Inline::Text(parts.join(" · ")),
                ])]));
            }
        }
        if let Some(toptext) = find_descendant_class(dom, fatitem, &prune.pruned, "toptext") {
            blocks.extend(ctx.convert_children_to_blocks(toptext));
        }
    }

    // 2. Threaded comments (`.athing.comtr` rows).
    let comment_rows: Vec<NodeId> = (0..dom.len())
        .map(NodeId)
        .filter(|&id| {
            !prune.pruned[id.0] && dom.has_class(id, "athing") && dom.has_class(id, "comtr")
        })
        .collect();

    if !comment_rows.is_empty() {
        blocks.push(Block::Heading {
            level: 2,
            id: None,
            content: vec![Inline::Text("Comments".to_owned())],
        });

        for row in comment_rows {
            let depth = detect_hn_comment_depth(dom, row, &prune.pruned).min(6);
            let author = find_descendant_class(dom, row, &prune.pruned, "hnuser")
                .map(|n| collapse_ws(&dom.text_content(n, Some(&prune.pruned))))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "anonymous".to_owned());
            let age = find_descendant_class(dom, row, &prune.pruned, "age")
                .map(|n| collapse_ws(&dom.text_content(n, Some(&prune.pruned))))
                .filter(|s| !s.is_empty());

            let Some(commtext) = find_descendant_class(dom, row, &prune.pruned, "commtext") else {
                continue;
            };
            let mut comment_blocks = Vec::new();
            let mut header_inlines = vec![Inline::Strong(vec![Inline::Text(author)])];
            if let Some(ts) = age {
                header_inlines.push(Inline::Text(" · ".to_owned()));
                header_inlines.push(Inline::Emphasis(vec![Inline::Text(ts)]));
            }
            comment_blocks.push(Block::Paragraph(header_inlines));
            comment_blocks.extend(ctx.convert_children_to_blocks(commtext));

            // Wrap by nesting depth (`depth == 0` -> 1 blockquote, `depth == 1` -> 2 nested, etc.).
            let mut wrapped = Block::BlockQuote(comment_blocks);
            for _ in 0..depth {
                wrapped = Block::BlockQuote(vec![wrapped]);
            }
            blocks.push(wrapped);
        }
    }

    if blocks.is_empty() {
        return None;
    }

    Some(Stage2Output {
        adapter: AdapterKind::Forum,
        confidence: Confidence::High,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: ctx.stripped_nodes,
        ..Stage2Output::default()
    })
}

pub(crate) fn detect_hn_comment_depth(dom: &Dom, row: NodeId, pruned: &[bool]) -> usize {
    if let Some(ind) = find_descendant_class(dom, row, pruned, "ind") {
        if let Some(raw_indent) = dom.attr(ind, "indent")
            && let Ok(level) = raw_indent.trim().parse::<usize>()
        {
            return level;
        }
        if let Some(img) = dom.find_first_tag(ind, "img")
            && let Some(raw_w) = dom.attr(img, "width")
            && let Ok(px) = raw_w.trim().parse::<usize>()
        {
            return px / 40;
        }
    }
    0
}

// ---------------------------------------------------------------------------
// Adapter 4: General Readability Article / Blog / SPA Scorer
// ---------------------------------------------------------------------------

fn extract_general_article(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Stage2Output {
    let mut local_pruned = prune.pruned.clone();
    let mut extra_stripped = 0usize;

    // 0. Publishing-platform profiles (Medium / Substack): harvest the header, then strip
    //    clap / like / restack / share bars, audio players and subscribe widgets.
    let site_header = crate::sites::detect_site_profile(dom, base_url).map(|profile| {
        crate::sites::apply_site_profile(profile, dom, &mut local_pruned, &mut extra_stripped)
    });

    // 1. Prune semantic/ARIA/class boilerplate chrome before scoring.
    prune_article_boilerplate(
        dom,
        dom.body_or_root(),
        false,
        &mut local_pruned,
        &mut extra_stripped,
    );

    // 1b. Label-led related cards / chrome sections, CTA & email-capture widgets, and
    //     stand-alone UI buttons (`Lees ook`, `Meest gelezen`, `Subscribe`, `Meer info`).
    //     Interactive controls are counted on the pre-eyesore state for honest SPA confidence.
    let controls_pruned = local_pruned.clone();
    crate::boilerplate::prune_reader_eyesores(
        dom,
        dom.body_or_root(),
        &mut local_pruned,
        &mut extra_stripped,
    );

    // 2. Prune high link-density (> 0.55) nav clusters & footer link farms in O(N).
    prune_high_link_density_nav_clusters(dom, &mut local_pruned, &mut extra_stripped);

    let body = dom.body_or_root();
    let root = if base_url.and_then(crate::news::news_page) == Some(crate::news::NewsPage::Article)
    {
        crate::news::story_root(dom, &local_pruned).unwrap_or(body)
    } else {
        body
    };
    let (best_node, best_score, link_density) = select_best_article_root(dom, root, &local_pruned);

    // Count interactive controls on the chosen root BEFORE button stripping for honest SPA confidence.
    let interactive_controls = count_interactive_controls(dom, best_node, &controls_pruned);
    let has_article_tag = dom.tag(best_node) == Some("article")
        || subtree_contains_tag(dom, best_node, &local_pruned, "article");

    let mut ctx = ConvertCtx {
        dom,
        pruned: &local_pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
        stripped_nodes: 0,
        footnotes: Vec::new(),
        emit_frame_notices: false,
    };

    let mut blocks = ctx.convert_children_to_blocks(best_node);
    crate::boilerplate::merge_implicit_figures(&mut blocks);
    crate::boilerplate::dedupe_consecutive_blocks(&mut blocks, &mut extra_stripped);
    post_process_blocks(&mut blocks, &mut extra_stripped, true);
    crate::boilerplate::hoist_title_heading(&mut blocks);
    if let Some(header) = site_header {
        crate::sites::insert_site_header(&mut blocks, header);
    }

    // Compute honest confidence (`docs/reader.md` §2), distinguishing sustained prose articles
    // from interactive dashboards / web apps / card directories.
    let text_words: usize = blocks.iter().map(block_word_count).sum();
    let (prose_paragraphs, prose_words) = measure_prose_stats(&blocks);
    let prose_ratio = prose_words as f64 / text_words.max(1) as f64;

    let is_interactive_app = !has_article_tag
        && (prose_paragraphs == 0
            || (prose_words < 45 && interactive_controls >= 4)
            || (prose_ratio < 0.25 && interactive_controls >= 3));

    let confidence = if blocks.is_empty() || text_words < 10 {
        Confidence::Low
    } else if is_interactive_app {
        if (prose_paragraphs == 0
            && (interactive_controls >= 3 || link_density > 0.30 || text_words < 80))
            || (prose_words < 30 && interactive_controls >= 4)
        {
            Confidence::Low
        } else {
            Confidence::Medium
        }
    } else if best_score >= 40.0
        && link_density <= 0.35
        && (has_article_tag || (prose_paragraphs >= 2 && prose_words >= 50 && prose_ratio >= 0.35))
    {
        Confidence::High
    } else if best_score >= 15.0 && link_density <= 0.55 {
        Confidence::Medium
    } else {
        Confidence::Low
    };

    Stage2Output {
        adapter: AdapterKind::Article,
        confidence,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: extra_stripped + ctx.stripped_nodes,
        ..Stage2Output::default()
    }
}

fn prune_article_boilerplate(
    dom: &Dom,
    id: NodeId,
    inside_article: bool,
    pruned: &mut [bool],
    stripped: &mut usize,
) {
    if pruned[id.0] {
        return;
    }

    if let NodeKind::Element(elem) = &dom.nodes[id.0].kind {
        let tag = elem.tag.as_str();
        let is_admonition = dom.attr(id, "class").is_some_and(|c| {
            let l = c.to_ascii_lowercase();
            l.contains("admonition")
                || l.contains("notecard")
                || l.contains("callout")
                || l.contains("markdown-alert")
        });

        let is_protected_landmark = matches!(tag, "html" | "body" | "main" | "article")
            || dom
                .attr(id, "role")
                .is_some_and(|r| r.eq_ignore_ascii_case("main"));

        let is_boilerplate_role = !is_protected_landmark
            && !is_admonition
            && dom.attr(id, "role").is_some_and(|r| {
                matches!(
                    r.trim().to_ascii_lowercase().as_str(),
                    "navigation"
                        | "banner"
                        | "contentinfo"
                        | "complementary"
                        | "search"
                        | "menubar"
                        | "toolbar"
                        | "tablist"
                        | "dialog"
                        | "alertdialog"
                )
            });

        let is_boilerplate_tag = matches!(tag, "nav" | "footer" | "form")
            || (tag == "aside" && !is_admonition)
            || (tag == "header" && !inside_article && !contains_primary_h1(dom, id, pruned));

        if is_boilerplate_tag
            || is_boilerplate_role
            || (!is_admonition && is_boilerplate_class_or_id(dom, id))
        {
            mark_subtree_pruned(dom, id, pruned, stripped);
            return;
        }

        let now_article = inside_article || tag == "article";
        let children = dom.children(id).to_vec();
        for child in children {
            prune_article_boilerplate(dom, child, now_article, pruned, stripped);
        }
        return;
    }

    let children = dom.children(id).to_vec();
    for child in children {
        prune_article_boilerplate(dom, child, inside_article, pruned, stripped);
    }
}

#[derive(Clone, Copy, Default)]
struct SubtreeLinkStats {
    total_chars: usize,
    link_chars: usize,
    link_count: usize,
    has_protected_descendant: bool,
    has_rich_content: bool,
    has_long_para: bool,
}

/// Single O(N) bottom-up pass that prunes navigation link clusters and footer link farms
/// (`link_density > 0.55` with short link labels and no prose/tables/figures/cards).
fn prune_high_link_density_nav_clusters(dom: &Dom, pruned: &mut [bool], stripped: &mut usize) {
    let n = dom.len();
    let mut stats = vec![SubtreeLinkStats::default(); n];

    let mut order = Vec::with_capacity(n);
    let mut stack = vec![(dom.root, false)];
    while let Some((id, expanded)) = stack.pop() {
        if pruned[id.0] {
            continue;
        }
        if expanded {
            order.push(id);
        } else {
            stack.push((id, true));
            for &c in dom.children(id).iter().rev() {
                if !pruned[c.0] {
                    stack.push((c, false));
                }
            }
        }
    }

    for &id in &order {
        let mut st = SubtreeLinkStats::default();
        match &dom.nodes[id.0].kind {
            NodeKind::Text(t) => {
                st.total_chars = t.chars().filter(|c| !c.is_whitespace()).count();
            }
            NodeKind::Element(e) => {
                let tag = e.tag.as_str();
                for &c in dom.children(id) {
                    if pruned[c.0] {
                        continue;
                    }
                    let cs = stats[c.0];
                    st.total_chars += cs.total_chars;
                    st.link_chars += cs.link_chars;
                    st.link_count += cs.link_count;
                    st.has_protected_descendant |= cs.has_protected_descendant;
                    st.has_rich_content |= cs.has_rich_content;
                    st.has_long_para |= cs.has_long_para;
                }
                if matches!(tag, "main" | "article")
                    || dom
                        .attr(id, "role")
                        .is_some_and(|r| r.eq_ignore_ascii_case("main"))
                {
                    st.has_protected_descendant = true;
                }
                if matches!(tag, "table" | "pre" | "blockquote" | "figure" | "math") {
                    st.has_rich_content = true;
                }
                if tag == "img" {
                    let is_tiny = dom
                        .attr(id, "width")
                        .and_then(|w| w.trim().trim_end_matches("px").parse::<f64>().ok())
                        .is_some_and(|w| w <= 32.0);
                    if !is_tiny {
                        st.has_rich_content = true;
                    }
                }
                if tag == "p" && st.total_chars >= 60 {
                    st.has_long_para = true;
                }
                if tag == "a" && st.total_chars > 0 {
                    st.link_chars = st.total_chars;
                    st.link_count = 1;
                }
            }
            NodeKind::Document => {
                for &c in dom.children(id) {
                    if !pruned[c.0] {
                        let cs = stats[c.0];
                        st.total_chars += cs.total_chars;
                        st.link_chars += cs.link_chars;
                        st.link_count += cs.link_count;
                    }
                }
            }
            _ => {}
        }
        stats[id.0] = st;
    }

    let mut walk = vec![dom.body_or_root()];
    while let Some(id) = walk.pop() {
        if pruned[id.0] {
            continue;
        }
        if let Some(tag) = dom.tag(id) {
            let is_container = matches!(tag, "div" | "ul" | "ol" | "section" | "header" | "footer");
            let is_protected = matches!(tag, "html" | "body" | "main" | "article")
                || dom
                    .attr(id, "role")
                    .is_some_and(|r| r.eq_ignore_ascii_case("main"));
            if is_container && !is_protected {
                let st = stats[id.0];
                if !st.has_protected_descendant
                    && !st.has_rich_content
                    && !st.has_long_para
                    && st.link_count >= 3
                    && st.total_chars > 0
                {
                    let link_density = st.link_chars as f64 / st.total_chars as f64;
                    let avg_link_chars = st.link_chars as f64 / st.link_count as f64;
                    if link_density > 0.55 && avg_link_chars <= 32.0 {
                        mark_subtree_pruned(dom, id, pruned, stripped);
                        continue;
                    }
                }
            }
        }
        for &c in dom.children(id).iter().rev() {
            if !pruned[c.0] {
                walk.push(c);
            }
        }
    }
}

fn contains_primary_h1(dom: &Dom, id: NodeId, pruned: &[bool]) -> bool {
    let mut stack = vec![id];
    while let Some(n) = stack.pop() {
        if pruned[n.0] {
            continue;
        }
        if dom.tag(n) == Some("h1") {
            let txt = dom.text_content(n, Some(pruned));
            if txt.split_whitespace().count() >= 3 {
                return true;
            }
        }
        for &c in dom.children(n) {
            stack.push(c);
        }
    }
    false
}

fn is_boilerplate_class_or_id(dom: &Dom, id: NodeId) -> bool {
    let tag = dom.tag(id).unwrap_or("");
    if matches!(tag, "html" | "body" | "main" | "article")
        || dom
            .attr(id, "role")
            .is_some_and(|r| r.eq_ignore_ascii_case("main"))
    {
        return false;
    }
    let combined = format!(
        "{} {}",
        dom.attr(id, "id").unwrap_or(""),
        dom.attr(id, "class").unwrap_or("")
    )
    .to_ascii_lowercase();
    if combined.trim().is_empty() {
        return false;
    }

    if combined.contains("article-body")
        || combined.contains("post-content")
        || combined.contains("entry-content")
        || combined.contains("markdown-body")
        || combined.contains("main-content")
        || combined.contains("page-content")
        || combined.contains("footnotes")
    {
        return false;
    }

    const NEGATIVE_SIGNALS: &[&str] = &[
        "newsletter",
        "subscribe",
        "related-posts",
        "related-articles",
        "recommended",
        "share-bar",
        "social-share",
        "share-buttons",
        "sidebar",
        "ad-slot",
        "ad-banner",
        "ad-container",
        "advertisement",
        "sponsored",
        "promo-box",
        "breadcrumb",
        "pagination",
        "site-nav",
        "site-header",
        "site-footer",
        "navbar",
        "nav-bar",
        "nav-menu",
        "topbar",
        "top-bar",
        "sticky-header",
        "sticky-nav",
        "app-header",
        "app-bar",
        "app-nav",
        "global-nav",
        "primary-nav",
        "mobile-menu",
        "mobile-nav",
        "auth-banner",
        "login-banner",
        "login-modal",
        "auth-modal",
        "signin-modal",
        "signup-modal",
        "paywall",
        "theme-toggle",
        "color-mode-toggle",
        "dark-mode-toggle",
        "footer-links",
        "footer-nav",
        "footer-grid",
        "link-farm",
        "floating-cta",
        "toast-container",
        "modal-backdrop",
        "modal-overlay",
        "cookie-",
        "consent-",
        "signup-box",
        "author-cta",
    ];

    NEGATIVE_SIGNALS.iter().any(|sig| combined.contains(sig))
}

fn select_best_article_root(dom: &Dom, body: NodeId, pruned: &[bool]) -> (NodeId, f64, f64) {
    let mut best_node = body;
    let mut best_score = f64::NEG_INFINITY;
    let mut best_ld = 0.0f64;

    let mut candidates = Vec::new();
    collect_candidate_containers(dom, body, pruned, &mut candidates);
    if !candidates.contains(&body) {
        candidates.push(body);
    }

    for &cand in &candidates {
        let (score, ld) = score_container(dom, cand, pruned);
        if score > best_score {
            best_score = score;
            best_node = cand;
            best_ld = ld;
        }
    }

    let has_any_article = candidates.iter().any(|&c| dom.tag(c) == Some("article"));
    if !has_any_article
        && let Some(&main_node) = candidates.iter().find(|&&c| {
            dom.tag(c) == Some("main")
                || dom
                    .attr(c, "role")
                    .is_some_and(|r| r.eq_ignore_ascii_case("main"))
        })
        && best_node != main_node
        && is_descendant_of(dom, best_node, main_node)
    {
        let main_chars = dom.text_content(main_node, Some(pruned)).trim().len();
        let best_chars = dom.text_content(best_node, Some(pruned)).trim().len();
        let (main_score, main_ld) = score_container(dom, main_node, pruned);
        if main_chars > 0 && best_chars * 100 < main_chars * 40 && main_ld <= 0.65 {
            best_node = main_node;
            best_score = main_score;
            best_ld = main_ld;
        }
    }

    (best_node, best_score, best_ld)
}

fn collect_candidate_containers(dom: &Dom, id: NodeId, pruned: &[bool], out: &mut Vec<NodeId>) {
    if pruned[id.0] {
        return;
    }
    if let Some(tag) = dom.tag(id) {
        if matches!(tag, "article" | "main" | "section" | "div" | "body")
            || dom.attr(id, "role") == Some("main")
        {
            out.push(id);
        }
        for &c in dom.children(id) {
            collect_candidate_containers(dom, c, pruned, out);
        }
    }
}

fn score_container(dom: &Dom, root: NodeId, pruned: &[bool]) -> (f64, f64) {
    let mut total_chars = 0usize;
    let mut link_chars = 0usize;
    let mut para_score = 0.0f64;
    let mut rich_bonus = 0.0f64;
    let mut list_item_bonus = 0.0f64;

    let mut stack = vec![(root, false)];
    while let Some((nid, in_link)) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        match &dom.nodes[nid.0].kind {
            NodeKind::Text(t) => {
                let len = t.trim().len();
                total_chars += len;
                if in_link {
                    link_chars += len;
                }
            }
            NodeKind::Element(e) => {
                let tag = e.tag.as_str();
                if tag == "p" {
                    let p_text = dom.text_content(nid, Some(pruned));
                    let p_len = p_text.trim().len();
                    if p_len >= 25 {
                        let commas = p_text.matches(',').count() as f64;
                        para_score += 2.0 + commas + (p_len as f64 / 80.0).min(8.0);
                    }
                } else if matches!(tag, "pre" | "table" | "blockquote" | "figure" | "math") {
                    rich_bonus += 6.0;
                } else if matches!(tag, "h1" | "h2" | "h3" | "h4") {
                    rich_bonus += 3.0;
                } else if tag == "li" && list_item_bonus < 12.0 {
                    let li_len = dom.text_content(nid, Some(pruned)).trim().len();
                    if li_len >= 25 {
                        list_item_bonus += 1.0;
                    }
                }
                let next_in_link = in_link || tag == "a";
                for &c in dom.children(nid) {
                    stack.push((c, next_in_link));
                }
            }
            _ => {}
        }
    }

    if total_chars == 0 {
        return (-100.0, 1.0);
    }

    let link_density = link_chars as f64 / total_chars.max(1) as f64;

    let mut landmark_bonus = match dom.tag(root) {
        Some("article") => 30.0,
        Some("main") => 22.0,
        Some("section") => 4.0,
        Some("body") => -5.0,
        _ => 0.0,
    };
    if dom.attr(root, "role") == Some("main") {
        landmark_bonus += 22.0;
    }

    let id_cls = format!(
        "{} {}",
        dom.attr(root, "id").unwrap_or(""),
        dom.attr(root, "class").unwrap_or("")
    )
    .to_ascii_lowercase();
    for pos in [
        "article", "post", "entry", "content", "prose", "markdown", "story", "body",
    ] {
        if id_cls.contains(pos) {
            landmark_bonus += 12.0;
            break;
        }
    }

    let raw_score = landmark_bonus
        + para_score
        + rich_bonus
        + list_item_bonus
        + (total_chars as f64 / 200.0).min(20.0);
    let final_score = raw_score * (1.0 - link_density * 0.85);
    (final_score, link_density)
}

fn count_interactive_controls(dom: &Dom, root: NodeId, pruned: &[bool]) -> usize {
    let mut count = 0usize;
    let mut stack = vec![root];
    while let Some(nid) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        if let Some(tag) = dom.tag(nid) {
            let is_ctrl = matches!(tag, "button" | "input" | "select" | "textarea")
                || dom.attr(nid, "role").is_some_and(|r| {
                    matches!(
                        r.trim().to_ascii_lowercase().as_str(),
                        "button" | "switch" | "tab" | "slider" | "combobox" | "searchbox"
                    )
                });
            if is_ctrl {
                count += 1;
            }
        }
        for &c in dom.children(nid) {
            stack.push(c);
        }
    }
    count
}

fn subtree_contains_tag(dom: &Dom, root: NodeId, pruned: &[bool], target_tag: &str) -> bool {
    let mut stack = vec![root];
    while let Some(nid) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        if dom.tag(nid) == Some(target_tag) {
            return true;
        }
        for &c in dom.children(nid) {
            stack.push(c);
        }
    }
    false
}

/// Deduplicates duplicate title headings, consecutive duplicate headings, and (when enabled)
/// repeated short UI/button/nav label paragraphs across SPA card lists.
fn post_process_blocks(blocks: &mut Vec<Block>, stripped: &mut usize, dedup_short_ui_labels: bool) {
    if blocks.is_empty() {
        return;
    }

    let mut short_label_counts: HashMap<String, usize> = HashMap::new();
    if dedup_short_ui_labels {
        for block in blocks.iter() {
            if let Some(label) = extract_repeatable_ui_label(block) {
                *short_label_counts.entry(label).or_insert(0) += 1;
            }
        }
    }

    let mut out = Vec::with_capacity(blocks.len());
    let mut first_h1_norm: Option<String> = None;
    let mut last_heading_norm: Option<String> = None;
    let mut last_short_para_norm: Option<String> = None;

    for block in blocks.drain(..) {
        match &block {
            Block::Heading { level, content, .. } => {
                let norm = normalize_heading_key(&inlines_plain_text(content));
                if norm.is_empty() {
                    *stripped += 1;
                    continue;
                }
                if last_heading_norm.as_deref() == Some(norm.as_str()) {
                    *stripped += 1;
                    continue;
                }
                if let Some(ref h1) = first_h1_norm
                    && *level <= 2
                    && h1 == &norm
                {
                    *stripped += 1;
                    continue;
                }
                if *level == 1 && first_h1_norm.is_none() {
                    first_h1_norm = Some(norm.clone());
                }
                last_heading_norm = Some(norm);
                last_short_para_norm = None;
                out.push(block);
            }
            Block::Paragraph(_) => {
                last_heading_norm = None;
                if dedup_short_ui_labels && let Some(label) = extract_repeatable_ui_label(&block) {
                    if last_short_para_norm.as_deref() == Some(label.as_str())
                        || short_label_counts.get(&label).copied().unwrap_or(0) >= 3
                    {
                        *stripped += 1;
                        continue;
                    }
                    last_short_para_norm = Some(label);
                } else {
                    last_short_para_norm = None;
                }
                out.push(block);
            }
            _ => {
                last_heading_norm = None;
                last_short_para_norm = None;
                out.push(block);
            }
        }
    }

    *blocks = out;
}

fn normalize_heading_key(raw: &str) -> String {
    collapse_ws(raw).to_ascii_lowercase()
}

fn extract_repeatable_ui_label(block: &Block) -> Option<String> {
    let Block::Paragraph(inlines) = block else {
        return None;
    };
    if !inlines.iter().all(|i| matches!(i, Inline::Text(_))) {
        return None;
    }
    let text = collapse_ws(&inlines_plain_text(inlines));
    if text.is_empty() || text.len() > 24 {
        return None;
    }
    let word_count = text.split_whitespace().count();
    if word_count == 0 || word_count > 3 {
        return None;
    }
    if text.ends_with(['.', '!', '?']) || text.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(text.to_ascii_lowercase())
}

fn measure_prose_stats(blocks: &[Block]) -> (usize, usize) {
    let mut prose_paragraphs = 0usize;
    let mut prose_words = 0usize;
    for block in blocks {
        match block {
            Block::Paragraph(inlines) => {
                let words = inlines_plain_text(inlines).split_whitespace().count();
                if words >= 14 {
                    prose_paragraphs += 1;
                    prose_words += words;
                }
            }
            Block::BlockQuote(inner) | Block::Alert { blocks: inner, .. } => {
                let (p, w) = measure_prose_stats(inner);
                prose_paragraphs += p;
                prose_words += w;
            }
            _ => {}
        }
    }
    (prose_paragraphs, prose_words)
}

fn block_word_count(block: &Block) -> usize {
    match block {
        Block::Heading { content, .. } | Block::Paragraph(content) => {
            inlines_plain_text(content).split_whitespace().count()
        }
        Block::CodeBlock { code, .. } => code.split_whitespace().count(),
        Block::BlockQuote(inner) | Block::Alert { blocks: inner, .. } => {
            inner.iter().map(block_word_count).sum()
        }
        Block::List { items, .. } => items
            .iter()
            .flat_map(|it| it.blocks.iter())
            .map(block_word_count)
            .sum(),
        Block::Table { headers, rows, .. } => {
            headers
                .iter()
                .map(|c| inlines_plain_text(c).split_whitespace().count())
                .sum::<usize>()
                + rows
                    .iter()
                    .flat_map(|r| r.iter())
                    .map(|c| inlines_plain_text(c).split_whitespace().count())
                    .sum::<usize>()
        }
        Block::MathBlock { tex } => tex.split_whitespace().count(),
        Block::Figure { alt, caption, .. } => caption.as_ref().map_or_else(
            || alt.split_whitespace().count(),
            |c| inlines_plain_text(c).split_whitespace().count(),
        ),
        Block::DefinitionList(items) => items
            .iter()
            .map(|it| {
                inlines_plain_text(&it.term).split_whitespace().count()
                    + it.definitions
                        .iter()
                        .flat_map(|d| d.iter())
                        .map(block_word_count)
                        .sum::<usize>()
            })
            .sum(),
        Block::ThematicBreak | Block::OmittedFrameNotice { .. } => 0,
    }
}

pub(crate) fn find_descendant_class(
    dom: &Dom,
    root: NodeId,
    pruned: &[bool],
    class_name: &str,
) -> Option<NodeId> {
    let mut stack = vec![root];
    while let Some(nid) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        if dom.has_class(nid, class_name) {
            return Some(nid);
        }
        for &c in dom.children(nid).iter().rev() {
            stack.push(c);
        }
    }
    None
}
