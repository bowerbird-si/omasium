//! Stage 2: Site-shape adapters (GitHub, Documentation, Forum), Readability Article
//! scorer, Full mode, and Selection Range extraction (`docs/reader.md` §2 Stage 2).

use crate::ast::{
    AdapterKind, Block, Confidence, ExtractMode, ExtractOptions, Inline, ListItem,
    SelectionAncestor, TableAlign,
};
use crate::convert::{ConvertCtx, inlines_are_empty};
use crate::dom::{Dom, NodeId, NodeKind};
use crate::metadata::collapse_ws;
use crate::prune::{PruneResult, mark_subtree_pruned};
use crate::url_hygiene::{UrlOutcome, sanitize_and_resolve_url};
use url::Url;

/// Result of Stage 2 + Stage 3 content selection and AST construction.
pub struct Stage2Output {
    pub adapter: AdapterKind,
    pub confidence: Confidence,
    pub blocks: Vec<Block>,
    pub footnotes: Vec<crate::ast::FootnoteDefinition>,
    pub sanitized_urls: usize,
    pub extra_stripped_nodes: usize,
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
    let body = dom.body_or_root();
    let mut ctx = ConvertCtx {
        dom,
        pruned: &prune.pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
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
        extra_stripped_nodes: 0,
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
            extra_stripped_nodes: 0,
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
        extra_stripped_nodes: 0,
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
    // 1. GitHub / Code Forge PR / Issue / Diff adapter.
    if is_github_page(dom, base_url)
        && let Some(out) = extract_github_page(dom, prune, options, base_url)
    {
        return out;
    }

    // 2. Forum / Hacker News threaded discussion adapter.
    if is_forum_page(dom, base_url)
        && let Some(out) = extract_forum_page(dom, prune, options, base_url)
    {
        return out;
    }

    // 3. Technical documentation (Rustdoc / MDN / Docusaurus / Sphinx / VitePress) adapter.
    if is_documentation_page(dom, base_url)
        && let Some(out) = extract_documentation_page(dom, prune, options, base_url)
    {
        return out;
    }

    // 4. General Readability Article / Blog scorer.
    extract_general_article(dom, prune, options, base_url)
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

    Some(Stage2Output {
        adapter: AdapterKind::GitHub,
        confidence: Confidence::High,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: extra_stripped,
    })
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
        footnotes: Vec::new(),
        emit_frame_notices: false,
    };
    let blocks = ctx.convert_children_to_blocks(content_root);
    if blocks.is_empty() {
        return None;
    }

    Some(Stage2Output {
        adapter: AdapterKind::Documentation,
        confidence: Confidence::High,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: extra_stripped,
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
        extra_stripped_nodes: 0,
    })
}

fn detect_hn_comment_depth(dom: &Dom, row: NodeId, pruned: &[bool]) -> usize {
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
// Adapter 4: General Readability Article / Blog Scorer
// ---------------------------------------------------------------------------

fn extract_general_article(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Stage2Output {
    let mut local_pruned = prune.pruned.clone();
    let mut extra_stripped = 0usize;

    // Prune non-content boilerplate chrome before scoring.
    prune_article_boilerplate(
        dom,
        dom.body_or_root(),
        false,
        &mut local_pruned,
        &mut extra_stripped,
    );

    let body = dom.body_or_root();
    let (best_node, best_score, link_density) = select_best_article_root(dom, body, &local_pruned);

    let mut ctx = ConvertCtx {
        dom,
        pruned: &local_pruned,
        cross_origin_frames: &prune.cross_origin_frames,
        base_url,
        options,
        sanitized_urls: 0,
        footnotes: Vec::new(),
        emit_frame_notices: false,
    };

    let blocks = ctx.convert_children_to_blocks(best_node);

    // Compute honest confidence (`docs/reader.md` §2).
    let text_words = dom
        .text_content(best_node, Some(&local_pruned))
        .split_whitespace()
        .count();
    let confidence = if blocks.is_empty() || text_words < 10 {
        Confidence::Low
    } else if best_score >= 40.0 && link_density <= 0.35 {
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
        extra_stripped_nodes: extra_stripped,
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

        let is_boilerplate_tag = matches!(tag, "nav" | "footer" | "form")
            || (tag == "aside" && !is_admonition)
            || (tag == "header" && !inside_article && !contains_primary_h1(dom, id, pruned));

        if is_boilerplate_tag || (!is_admonition && is_boilerplate_class_or_id(dom, id)) {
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
    if matches!(tag, "html" | "body" | "main" | "article") {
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

    // Do not strip elements with strong positive article signals.
    if combined.contains("article-body")
        || combined.contains("post-content")
        || combined.contains("entry-content")
        || combined.contains("markdown-body")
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
                } else if matches!(tag, "h1" | "h2" | "h3") {
                    rich_bonus += 3.0;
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

    let raw_score =
        landmark_bonus + para_score + rich_bonus + (total_chars as f64 / 200.0).min(20.0);
    let final_score = raw_score * (1.0 - link_density * 0.85);
    (final_score, link_density)
}

fn find_descendant_class(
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
