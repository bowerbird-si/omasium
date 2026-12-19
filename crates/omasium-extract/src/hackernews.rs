//! Dedicated Hacker News (`news.ycombinator.com`) site-shape adapter.
//!
//! HN renders every item page as nested layout `<table>`s: a `table.fatitem` submission
//! header (title, external link, `.subline` points/author/age/comment count, optional
//! Ask/Show HN `.toptext`), followed by a flat list of `tr.athing.comtr` comment rows whose
//! reply depth is only encoded by the `td.ind[indent]` attribute (or the width of its
//! `s.gif` spacer image, 40 px per level). Generic readability scoring flattens this into
//! vote arrows, `[–]` toggles, `parent | context | next | reply` nav soup, and the reply
//! `<textarea>`; this adapter rebuilds the real document instead:
//!
//! - `# Title`, `**Link:** <url>` (omitted for Ask/Show HN self posts) and a single
//!   `*points · by author · age · N comments*` meta line;
//! - the self-text body, with HN `>` quote paragraphs turned into real blockquotes;
//! - a `## Comments` section where each comment is a `**author** · *age*` block nested
//!   in one blockquote level per reply depth. Collapsed (`coll` / `noshow`), dead
//!   (`.cdd`, `[dead]`, `[flagged]`) and `[deleted]` comments are dropped together with
//!   their reply subtree.

use crate::adapters::{
    MetadataHints, Stage2Output, detect_hn_comment_depth, find_descendant_class,
};
use crate::ast::{AdapterKind, Block, Confidence, ExtractOptions, Inline, ListItem};
use crate::convert::{ConvertCtx, inlines_plain_text};
use crate::dom::{Dom, NodeId};
use crate::metadata::collapse_ws;
use crate::prune::{PruneResult, mark_subtree_pruned};
use crate::url_hygiene::{UrlOutcome, sanitize_and_resolve_url};
use url::Url;

/// Maximum rendered reply nesting (deeper replies are clamped to this level).
const MAX_COMMENT_DEPTH: usize = 8;

/// Classes that only ever appear on real HN pages (header bar, vote arrows, comment
/// toggles and navs). Requiring one of them keeps minimal HN-shaped forum markup on the
/// generic `Forum` adapter while routing genuine HN pages / live DOM snapshots here.
const HN_CHROME_CLASSES: &[&str] = &[
    "pagetop",
    "hnname",
    "votelinks",
    "votearrow",
    "togg",
    "navs",
    "subline",
    "morelink",
];

/// Detects a genuine Hacker News item page: HN layout markers (`table#hnmain`,
/// `table.fatitem`, `tr.athing.comtr`) together with HN page chrome.
pub(crate) fn is_hackernews_page(dom: &Dom) -> bool {
    let mut shape = false;
    let mut chrome = false;
    for idx in 0..dom.len() {
        let id = NodeId(idx);
        let Some(tag) = dom.tag(id) else {
            continue;
        };
        if !shape {
            shape = match tag {
                "table" => dom.id_attr(id) == Some("hnmain") || dom.has_class(id, "fatitem"),
                "tr" => dom.has_class(id, "athing") && dom.has_class(id, "comtr"),
                _ => false,
            };
        }
        if !chrome && dom.attr(id, "class").is_some() {
            chrome = HN_CHROME_CLASSES.iter().any(|c| dom.has_class(id, c));
        }
        if shape && chrome {
            return true;
        }
    }
    false
}

/// Builds the Hacker News submission + comment tree document.
pub(crate) fn extract_hackernews_page(
    dom: &Dom,
    prune: &PruneResult,
    options: &ExtractOptions,
    base_url: Option<&Url>,
) -> Option<Stage2Output> {
    let mut local_pruned = prune.pruned.clone();
    let mut extra_stripped = 0usize;

    // Strip vote arrows, `[–]` toggles, `parent | context | next` navs, reply links,
    // the header bar and the reply `<form>` / `<textarea>`.
    for idx in 0..dom.len() {
        let id = NodeId(idx);
        if local_pruned[idx] {
            continue;
        }
        let is_chrome = matches!(dom.tag(id), Some("form" | "textarea" | "input"))
            || ["votelinks", "votearrow", "navs", "togg", "reply", "pagetop"]
                .iter()
                .any(|c| dom.has_class(id, c));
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
    let mut hints = MetadataHints::default();
    let mut submitter: Option<String> = None;

    // Story lists pair each ranked row with a following metadata row.
    if base_url.and_then(Url::host_str) == Some("news.ycombinator.com")
        && let Some(list) = story_list(dom, &local_pruned, base_url, options)
    {
        blocks.push(list);
    }

    // 1. Submission header (`table.fatitem`).
    if let Some(fatitem) = (0..dom.len())
        .map(NodeId)
        .find(|&id| !local_pruned[id.0] && dom.has_class(id, "fatitem"))
    {
        if let Some(titleline) = find_descendant_class(dom, fatitem, &local_pruned, "titleline")
            && let Some(a) = dom.find_first_tag(titleline, "a")
        {
            let title_text = collapse_ws(&dom.text_content(a, Some(&local_pruned)));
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
                && !is_hn_item_url(&href, raw_href)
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

        let subline = find_descendant_class(dom, fatitem, &local_pruned, "subline")
            .or_else(|| find_descendant_class(dom, fatitem, &local_pruned, "subtext"));
        if let Some(sub) = subline {
            let score = find_descendant_class(dom, sub, &local_pruned, "score")
                .map(|n| collapse_ws(&dom.text_content(n, Some(&local_pruned))))
                .filter(|s| !s.is_empty());
            let user = find_hn_user(dom, sub, &local_pruned);
            let age_node = find_descendant_class(dom, sub, &local_pruned, "age");
            let age = age_node
                .map(|n| collapse_ws(&dom.text_content(n, Some(&local_pruned))))
                .filter(|s| !s.is_empty());
            let comments = find_comment_count(dom, sub, &local_pruned);

            let mut parts = Vec::new();
            parts.extend(score);
            if let Some(u) = &user {
                parts.push(format!("by {u}"));
            }
            parts.extend(age);
            parts.extend(comments);
            if !parts.is_empty() {
                blocks.push(Block::Paragraph(vec![Inline::Emphasis(vec![
                    Inline::Text(parts.join(" · ")),
                ])]));
            }

            hints.published = age_node.and_then(|n| hn_timestamp(dom, n));
            hints.author.clone_from(&user);
            submitter = user;
        }

        if let Some(toptext) = find_descendant_class(dom, fatitem, &local_pruned, "toptext") {
            let body = convert_hn_text(&mut ctx, toptext);
            blocks.extend(body);
        }
    }

    // 2. Comment tree (`tr.athing.comtr`, flat rows with `td.ind[indent]` depth).
    let rows: Vec<NodeId> = (0..dom.len())
        .map(NodeId)
        .filter(|&id| {
            !local_pruned[id.0]
                && dom.tag(id) == Some("tr")
                && dom.has_class(id, "athing")
                && dom.has_class(id, "comtr")
        })
        .collect();

    let mut comment_blocks = Vec::new();
    let mut skip_deeper_than: Option<usize> = None;
    for row in rows {
        let depth = detect_hn_comment_depth(dom, row, &local_pruned);
        if let Some(limit) = skip_deeper_than {
            if depth > limit {
                extra_stripped += 1;
                continue;
            }
            skip_deeper_than = None;
        }

        let Some(comment) = convert_hn_comment(&mut ctx, row, submitter.as_deref()) else {
            // Collapsed / dead / deleted comment: drop it together with its reply subtree.
            skip_deeper_than = Some(depth);
            extra_stripped += 1;
            continue;
        };

        let mut wrapped = Block::BlockQuote(comment);
        for _ in 0..depth.min(MAX_COMMENT_DEPTH) {
            wrapped = Block::BlockQuote(vec![wrapped]);
        }
        comment_blocks.push(wrapped);
    }

    if !comment_blocks.is_empty() {
        blocks.push(Block::Heading {
            level: 2,
            id: None,
            content: vec![Inline::Text("Comments".to_owned())],
        });
        blocks.extend(comment_blocks);
    }

    if blocks.is_empty() {
        return None;
    }

    Some(Stage2Output {
        adapter: AdapterKind::HackerNews,
        confidence: Confidence::High,
        blocks,
        footnotes: ctx.footnotes,
        sanitized_urls: ctx.sanitized_urls,
        extra_stripped_nodes: extra_stripped + ctx.stripped_nodes,
        hints,
    })
}

fn story_list(
    dom: &Dom,
    pruned: &[bool],
    base: Option<&Url>,
    options: &ExtractOptions,
) -> Option<Block> {
    let mut items = Vec::new();
    let mut start = 1;
    let text = |id| collapse_ws(&dom.text_content(id, Some(pruned)));
    for row in (0..dom.len())
        .map(NodeId)
        .filter(|r| !pruned[r.0] && dom.tag(*r) == Some("tr") && dom.has_class(*r, "athing"))
    {
        let find = |scope, class| find_descendant_class(dom, scope, pruned, class);
        let Some(rank) =
            find(row, "rank").and_then(|n| text(n).trim_end_matches('.').parse::<u64>().ok())
        else {
            continue;
        };
        let Some(line) = find(row, "titleline") else {
            continue;
        };
        let Some(link) = dom.find_first_tag(line, "a").filter(|n| !pruned[n.0]) else {
            continue;
        };
        let Some(raw) = dom.attr(link, "href") else {
            continue;
        };
        let UrlOutcome::Safe(href) =
            sanitize_and_resolve_url(raw, base, options.strip_tracking_params)
        else {
            continue;
        };
        let mut content = vec![Inline::Link {
            href,
            title: None,
            content: vec![Inline::Text(text(link))],
        }];
        if let Some(domain) = find(line, "sitestr") {
            content.push(Inline::Text(format!(" ({})", text(domain))));
        }
        let siblings = dom.children(dom.parent(row)?);
        if let Some(next) = siblings
            .iter()
            .skip_while(|&&n| n != row)
            .skip(1)
            .copied()
            .find(|&n| dom.tag(n) == Some("tr"))
            && let Some(sub) = find(next, "subtext")
        {
            let meta = [
                find(sub, "score").map(text),
                find_hn_user(dom, sub, pruned),
                find(sub, "age").map(text),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
            if !meta.is_empty() {
                content.push(Inline::Text(format!(" · {}", meta.join(" · "))));
            }
            if let Some(id) = dom.id_attr(row).and_then(|s| s.parse::<u64>().ok()) {
                content.push(Inline::Text(" · ".into()));
                content.push(Inline::Link {
                    href: format!("https://news.ycombinator.com/item?id={id}"),
                    title: None,
                    content: vec![Inline::Text(
                        find_comment_count(dom, sub, pruned).unwrap_or_else(|| "discuss".into()),
                    )],
                });
            }
        }
        if items.is_empty() {
            start = rank;
        }
        items.push(ListItem {
            checked: None,
            blocks: vec![Block::Paragraph(content)],
        });
    }
    (!items.is_empty()).then_some(Block::List {
        ordered: true,
        start,
        items,
    })
}

/// Converts one `tr.athing.comtr` row into `[**author** · *age*, body...]`, or `None`
/// when the comment is collapsed, dead, flagged or deleted.
fn convert_hn_comment(
    ctx: &mut ConvertCtx<'_>,
    row: NodeId,
    submitter: Option<&str>,
) -> Option<Vec<Block>> {
    let dom = ctx.dom;
    if dom.has_class(row, "coll") || dom.has_class(row, "noshow") {
        return None;
    }
    let commtext = find_descendant_class(dom, row, ctx.pruned, "commtext")?;
    if dom.has_class(commtext, "cdd") {
        return None;
    }
    let comhead = find_descendant_class(dom, row, ctx.pruned, "comhead");
    if let Some(head) = comhead {
        let head_text = dom.text_content(head, Some(ctx.pruned));
        if head_text.contains("[dead]") || head_text.contains("[flagged]") {
            return None;
        }
    }

    let body = convert_hn_text(ctx, commtext);
    let body_text = collapse_ws(
        &body
            .iter()
            .map(block_plain_text)
            .collect::<Vec<_>>()
            .join(" "),
    );
    if body_text.is_empty() || matches!(body_text.as_str(), "[deleted]" | "[dead]" | "[flagged]") {
        return None;
    }

    let scope = comhead.unwrap_or(row);
    let author = find_hn_user(dom, scope, ctx.pruned).unwrap_or_else(|| "anonymous".to_owned());
    let age = find_descendant_class(dom, scope, ctx.pruned, "age")
        .map(|n| collapse_ws(&dom.text_content(n, Some(ctx.pruned))))
        .filter(|s| !s.is_empty());

    let is_op = submitter.is_some_and(|s| s == author);
    let mut header = vec![Inline::Strong(vec![Inline::Text(author)])];
    if is_op {
        header.push(Inline::Text(" (OP)".to_owned()));
    }
    if let Some(ts) = age {
        header.push(Inline::Text(" · ".to_owned()));
        header.push(Inline::Emphasis(vec![Inline::Text(ts)]));
    }

    let mut out = Vec::with_capacity(body.len() + 1);
    out.push(Block::Paragraph(header));
    out.extend(body);
    Some(out)
}

/// Converts HN comment / self-text markup, turning `>`-prefixed quote paragraphs into
/// blockquotes and expanding HN's truncated (`https://example.com/very/lo...`) link labels.
fn convert_hn_text(ctx: &mut ConvertCtx<'_>, node: NodeId) -> Vec<Block> {
    let blocks = ctx.convert_children_to_blocks(node);
    blocks.into_iter().map(polish_hn_block).collect()
}

fn polish_hn_block(block: Block) -> Block {
    match block {
        Block::Paragraph(mut inlines) => {
            expand_truncated_links(&mut inlines);
            if let Some(Inline::Text(first)) = inlines.first_mut()
                && let Some(rest) = first.strip_prefix('>')
            {
                let stripped = rest.trim_start().to_owned();
                if stripped.is_empty() {
                    inlines.remove(0);
                } else {
                    *first = stripped;
                }
                if inlines.is_empty() {
                    return Block::Paragraph(inlines);
                }
                return Block::BlockQuote(vec![Block::Paragraph(inlines)]);
            }
            Block::Paragraph(inlines)
        }
        Block::List {
            ordered,
            start,
            items,
        } => Block::List {
            ordered,
            start,
            items: items
                .into_iter()
                .map(|item| ListItem {
                    checked: item.checked,
                    blocks: item.blocks.into_iter().map(polish_hn_block).collect(),
                })
                .collect(),
        },
        other => other,
    }
}

fn expand_truncated_links(inlines: &mut [Inline]) {
    for inline in inlines.iter_mut() {
        if let Inline::Link { href, content, .. } = inline
            && let [Inline::Text(label)] = content.as_slice()
            && let Some(prefix) = label.strip_suffix("...")
            && prefix.len() >= 8
            && href.starts_with(prefix)
        {
            *content = vec![Inline::Text(href.clone())];
        }
    }
}

fn block_plain_text(block: &Block) -> String {
    match block {
        Block::Paragraph(inlines)
        | Block::Heading {
            content: inlines, ..
        } => inlines_plain_text(inlines),
        Block::BlockQuote(inner) => inner
            .iter()
            .map(block_plain_text)
            .collect::<Vec<_>>()
            .join(" "),
        Block::CodeBlock { code, .. } => code.clone(),
        Block::List { items, .. } => items
            .iter()
            .flat_map(|it| it.blocks.iter())
            .map(block_plain_text)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::from("\u{fffc}"),
    }
}

/// Finds the HN username link (`a.hnuser`, or any `a[href^="user?id="]` on newer markup).
fn find_hn_user(dom: &Dom, scope: NodeId, pruned: &[bool]) -> Option<String> {
    let mut stack = vec![scope];
    while let Some(nid) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        if dom.tag(nid) == Some("a")
            && (dom.has_class(nid, "hnuser")
                || dom.attr(nid, "href").is_some_and(|h| {
                    h.trim_start_matches('/').starts_with("user?id=")
                        || h.starts_with("https://news.ycombinator.com/user?id=")
                }))
        {
            let name = collapse_ws(&dom.text_content(nid, Some(pruned)));
            if !name.is_empty() {
                return Some(name);
            }
        }
        for &c in dom.children(nid).iter().rev() {
            stack.push(c);
        }
    }
    None
}

/// Finds the `N comments` / `discuss` link in the submission subline.
fn find_comment_count(dom: &Dom, scope: NodeId, pruned: &[bool]) -> Option<String> {
    let mut stack = vec![scope];
    while let Some(nid) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        if dom.tag(nid) == Some("a") {
            let text = collapse_ws(&dom.text_content(nid, Some(pruned)).replace('\u{a0}', " "));
            let lower = text.to_ascii_lowercase();
            if lower.ends_with(" comments") || lower.ends_with(" comment") {
                return Some(text);
            }
        }
        for &c in dom.children(nid).iter().rev() {
            stack.push(c);
        }
    }
    None
}

/// Reads the ISO timestamp HN stores in `span.age[title="2026-12-17T14:24:41 1765981481"]`.
fn hn_timestamp(dom: &Dom, age: NodeId) -> Option<String> {
    let raw = dom.attr(age, "title")?;
    let first = raw.split_whitespace().next()?;
    (first.len() >= 10 && first.as_bytes().get(4) == Some(&b'-')).then(|| first.to_owned())
}

/// Returns `true` when the title link points back at the HN item itself (Ask HN / Show HN
/// self posts, polls, job posts without an external URL).
fn is_hn_item_url(resolved: &str, raw: &str) -> bool {
    let raw = raw.trim();
    if raw.starts_with("item?id=") {
        return true;
    }
    Url::parse(resolved).is_ok_and(|u| {
        u.host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("news.ycombinator.com"))
            && u.path() == "/item"
    })
}
