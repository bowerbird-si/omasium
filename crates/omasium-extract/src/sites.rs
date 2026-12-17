//! Publishing-platform profiles for the Article adapter (Medium & Substack).
//!
//! Both platforms are served from many custom domains, so detection combines the host
//! with stable DOM markers. A profile strips the platform's engagement chrome (clap /
//! like / restack / share bars, audio players, follow cards, subscribe widgets) and
//! rebuilds a crisp header: `# Title`, an italic standfirst (subtitle) and a single
//! `*Author · 7 min read · Dec 19, 2016*` byline instead of avatar + link + counter soup.

use crate::ast::{Block, Inline};
use crate::dom::{Dom, NodeId, NodeKind};
use crate::metadata::collapse_ws;
use crate::prune::mark_subtree_pruned;
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SiteProfile {
    Medium,
    Substack,
}

/// Header facts harvested before the platform chrome is pruned.
#[derive(Clone, Debug, Default)]
pub(crate) struct SiteHeader {
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub byline: Option<String>,
}

/// Detects Medium (incl. custom-domain publications) and Substack (incl. custom domains).
pub(crate) fn detect_site_profile(dom: &Dom, base_url: Option<&Url>) -> Option<SiteProfile> {
    if let Some(host) = base_url.and_then(Url::host_str) {
        let h = host.to_ascii_lowercase();
        if h == "medium.com" || h.ends_with(".medium.com") {
            return Some(SiteProfile::Medium);
        }
        if h.ends_with(".substack.com") {
            return Some(SiteProfile::Substack);
        }
    }
    let mut substack_body = false;
    let mut substack_chrome = false;
    for idx in 0..dom.len() {
        let id = NodeId(idx);
        let Some(tag) = dom.tag(id) else {
            continue;
        };
        if tag == "meta"
            && dom
                .attr(id, "property")
                .or_else(|| dom.attr(id, "name"))
                .is_some_and(|p| p.eq_ignore_ascii_case("al:android:package"))
            && dom
                .attr(id, "content")
                .is_some_and(|c| c.trim() == "com.medium.reader")
        {
            return Some(SiteProfile::Medium);
        }
        if dom.attr(id, "class").is_none() && dom.attr(id, "data-testid").is_none() {
            continue;
        }
        if dom.has_class(id, "pw-post-body-paragraph")
            || dom.has_class(id, "pw-post-title")
            || dom.attr(id, "data-testid") == Some("storyTitle")
        {
            return Some(SiteProfile::Medium);
        }
        substack_body |= dom.has_class(id, "available-content");
        substack_chrome |= dom.has_class(id, "post-ufi")
            || dom.has_class(id, "subscription-widget-wrap")
            || dom.has_class(id, "subscribe-widget")
            || (tag == "h1" && dom.has_class(id, "post-title"));
        if substack_body && substack_chrome {
            return Some(SiteProfile::Substack);
        }
    }
    None
}

/// Harvests the header and prunes the platform chrome into `pruned`.
pub(crate) fn apply_site_profile(
    profile: SiteProfile,
    dom: &Dom,
    pruned: &mut [bool],
    stripped: &mut usize,
) -> SiteHeader {
    match profile {
        SiteProfile::Medium => apply_medium(dom, pruned, stripped),
        SiteProfile::Substack => apply_substack(dom, pruned, stripped),
    }
}

fn apply_medium(dom: &Dom, pruned: &mut [bool], stripped: &mut usize) -> SiteHeader {
    let first_text = |pred: &dyn Fn(NodeId) -> bool| -> Option<String> {
        (0..dom.len())
            .map(NodeId)
            .find(|&id| !pruned[id.0] && pred(id))
            .map(|id| collapse_ws(&dom.text_content(id, Some(pruned))))
            .filter(|s| !s.is_empty())
    };
    let testid = |id: NodeId, v: &str| dom.attr(id, "data-testid") == Some(v);

    let title = first_text(&|id| {
        dom.tag(id) == Some("h1")
            && (testid(id, "storyTitle") || dom.has_class(id, "pw-post-title"))
    });
    let subtitle_node = (0..dom.len())
        .map(NodeId)
        .find(|&id| !pruned[id.0] && dom.has_class(id, "pw-subtitle-paragraph"));
    let subtitle = subtitle_node
        .map(|id| collapse_ws(&dom.text_content(id, Some(pruned))))
        .filter(|s| !s.is_empty());
    let author = first_text(&|id| testid(id, "authorName") || dom.has_class(id, "pw-author-name"));
    let read_time =
        first_text(&|id| testid(id, "storyReadTime") || dom.has_class(id, "pw-reading-time"));
    let date =
        first_text(&|id| testid(id, "storyPublishDate") || dom.has_class(id, "pw-published-date"));
    let byline = join_byline([author, read_time, date]);

    if let Some(id) = subtitle_node {
        mark_subtree_pruned(dom, id, pruned, stripped);
    }

    const MEDIUM_CHROME_TESTIDS: &[&str] = &[
        "headerClapButton",
        "footerClapButton",
        "headerBookmarkButton",
        "footerBookmarkButton",
        "audioPlayButton",
        "headerSocialShareButton",
        "footerSocialShareButton",
        "authorPhoto",
        "authorName",
        "storyReadTime",
        "storyPublishDate",
        "publicationName",
        "post-preview",
    ];
    const MEDIUM_CHROME_CLASSES: &[&str] = &[
        "speechify-ignore",
        "pw-multi-vote-icon",
        "pw-multi-vote-count",
        "pw-responses-count",
        "pw-author-name",
        "pw-reading-time",
        "pw-published-date",
    ];
    for idx in 0..dom.len() {
        let id = NodeId(idx);
        if pruned[idx] {
            continue;
        }
        let chrome = dom
            .attr(id, "data-testid")
            .is_some_and(|t| MEDIUM_CHROME_TESTIDS.contains(&t))
            || dom
                .attr(id, "aria-label")
                .is_some_and(|l| l.eq_ignore_ascii_case("responses"))
            || MEDIUM_CHROME_CLASSES.iter().any(|c| dom.has_class(id, c));
        if chrome {
            mark_subtree_pruned(dom, id, pruned, stripped);
        }
    }

    SiteHeader {
        title,
        subtitle,
        byline,
    }
}

fn apply_substack(dom: &Dom, pruned: &mut [bool], stripped: &mut usize) -> SiteHeader {
    let header_node = (0..dom.len())
        .map(NodeId)
        .find(|&id| !pruned[id.0] && dom.has_class(id, "post-header"));
    let scope = header_node.unwrap_or(dom.body_or_root());

    let find_in = |pred: &dyn Fn(NodeId) -> bool| -> Option<NodeId> {
        let mut stack = vec![scope];
        while let Some(n) = stack.pop() {
            if pruned[n.0] {
                continue;
            }
            if pred(n) {
                return Some(n);
            }
            stack.extend(dom.children(n).iter().rev().copied());
        }
        None
    };
    let text_of = |id: NodeId| collapse_ws(&dom.text_content(id, Some(pruned)));

    let subtitle_node = find_in(&|id| {
        matches!(dom.tag(id), Some("h3" | "h2" | "div")) && has_class_prefix(dom, id, "subtitle")
    });
    // Classic posts use `h1.post-title`; podcast / video posts render the title as an
    // `<h2 class="title-XXXX">` (CSS-module hash) right before the subtitle.
    let title_node = find_in(&|id| dom.tag(id) == Some("h1") && dom.has_class(id, "post-title"))
        .or_else(|| {
            let sub = subtitle_node?;
            let parent = dom.parent(sub)?;
            dom.children(parent)
                .iter()
                .copied()
                .take_while(|&c| c != sub)
                .filter(|&c| matches!(dom.tag(c), Some("h1" | "h2")))
                .last()
        });
    let title = title_node.map(text_of).filter(|s| !s.is_empty());
    let subtitle = subtitle_node.map(text_of).filter(|s| !s.is_empty());

    let byline = find_in(&|id| dom.has_class(id, "byline-wrapper")).and_then(|wrap| {
        let mut authors: Vec<String> = Vec::new();
        let mut date: Option<String> = None;
        let mut stack = vec![wrap];
        while let Some(n) = stack.pop() {
            if pruned[n.0] {
                continue;
            }
            match dom.tag(n) {
                Some("a") => {
                    let t = text_of(n);
                    if !t.is_empty() && !authors.contains(&t) {
                        authors.push(t);
                    }
                    continue;
                }
                Some("time") => {
                    if date.is_none() {
                        date = Some(text_of(n)).filter(|s| !s.is_empty());
                    }
                    continue;
                }
                _ => {}
            }
            stack.extend(dom.children(n).iter().rev().copied());
        }
        let author = (!authors.is_empty()).then(|| authors.join(", "));
        join_byline([author, None, date])
    });

    let byline_node = find_in(&|id| dom.has_class(id, "byline-wrapper"));
    match header_node {
        Some(h) => mark_subtree_pruned(dom, h, pruned, stripped),
        None => {
            for n in [title_node, subtitle_node, byline_node]
                .into_iter()
                .flatten()
            {
                mark_subtree_pruned(dom, n, pruned, stripped);
            }
        }
    }

    const SUBSTACK_CHROME_CLASSES: &[&str] = &[
        "post-ufi",
        "subscription-widget-wrap",
        "subscription-widget-wrap-editor",
        "subscription-widget",
        "subscribe-widget",
        "subscribe-footer",
        "post-footer",
        "comments-section",
        "share-dialog",
        "button-wrapper",
        "captioned-button-wrap",
        "paywall",
        "paywall-jump",
        "image-link-expand",
        "single-post-section",
        "post-end-cta-full",
        "video-player",
        "video-player-wrapper",
        "shows-video-player-container",
        "playerRoot",
        "playerShell",
        "audio-player",
        "audio-player-wrapper",
    ];
    for idx in 0..dom.len() {
        let id = NodeId(idx);
        if pruned[idx] {
            continue;
        }
        let chrome = SUBSTACK_CHROME_CLASSES
            .iter()
            .any(|c| has_class_prefix(dom, id, c))
            || dom.id_attr(id) == Some("discussion");
        if chrome {
            mark_subtree_pruned(dom, id, pruned, stripped);
        }
    }

    SiteHeader {
        title,
        subtitle,
        byline,
    }
}

/// Matches a class token exactly or as a CSS-module hashed variant (`subtitle-HEEcLo`,
/// `playerRoot-b3mviO`): the suffix must look like a short generated hash.
fn has_class_prefix(dom: &Dom, id: NodeId, prefix: &str) -> bool {
    dom.attr(id, "class").is_some_and(|cls| {
        cls.split_whitespace().any(|t| {
            t == prefix
                || t.strip_prefix(prefix)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .is_some_and(|hash| {
                        (4..=8).contains(&hash.len())
                            && hash.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                            && hash
                                .chars()
                                .any(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                    })
        })
    })
}

fn join_byline<const N: usize>(parts: [Option<String>; N]) -> Option<String> {
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Inserts `# Title`, the italic standfirst and the byline at the top of `blocks`.
pub(crate) fn insert_site_header(blocks: &mut Vec<Block>, header: SiteHeader) {
    let h1_idx = blocks
        .iter()
        .position(|b| matches!(b, Block::Heading { level: 1, .. }));
    let insert_at = match h1_idx {
        Some(i) => i + 1,
        None => match header.title {
            Some(t) => {
                blocks.insert(
                    0,
                    Block::Heading {
                        level: 1,
                        id: None,
                        content: vec![Inline::Text(t)],
                    },
                );
                1
            }
            None => 0,
        },
    };
    let mut extra = Vec::new();
    if let Some(sub) = header
        .subtitle
        .filter(|s| s.chars().any(char::is_alphanumeric))
    {
        // Drop a body paragraph duplicating the standfirst (some themes render it twice).
        blocks.retain(|b| !matches!(b, Block::Paragraph(i) if is_plain_text_equal(i, &sub)));
        extra.push(Block::Paragraph(vec![Inline::Emphasis(vec![
            Inline::Text(sub),
        ])]));
    }
    if let Some(by) = header.byline {
        extra.push(Block::Paragraph(vec![Inline::Emphasis(vec![
            Inline::Text(by),
        ])]));
    }
    let at = insert_at.min(blocks.len());
    blocks.splice(at..at, extra);
}

fn is_plain_text_equal(inlines: &[Inline], text: &str) -> bool {
    let mut buf = String::new();
    for i in inlines {
        match i {
            Inline::Text(t) => buf.push_str(t),
            Inline::Emphasis(c) | Inline::Strong(c) => {
                for ci in c {
                    if let Inline::Text(t) = ci {
                        buf.push_str(t);
                    }
                }
            }
            _ => return false,
        }
    }
    collapse_ws(&buf) == text
}

/// Returns `true` when `id` is (inside) a Substack footnote definition block.
pub(crate) fn is_substack_footnote(dom: &Dom, id: NodeId) -> bool {
    dom.tag(id) == Some("div")
        && dom.has_class(id, "footnote")
        && dom.children(id).iter().any(|&c| {
            matches!(&dom.nodes[c.0].kind, NodeKind::Element(_))
                && dom.has_class(c, "footnote-content")
        })
}
