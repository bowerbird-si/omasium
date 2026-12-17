//! Universal Reader Mode eyesore removal for Article mode.
//!
//! Modern news sites (VRT NWS, The Verge, Ars Technica), Medium and Substack ship almost
//! no semantic class hooks for their in-article clutter: Tailwind / CSS-module class soup,
//! client-rendered cards, and `role="button"` divs. This module therefore detects clutter
//! by what a reader *sees*:
//!
//! 1. **Label-led blocks** — containers whose leading visible text is a well-known
//!    widget label (`Lees ook`, `Bekijk ook`, `Read more`, `Related`, `Most popular`,
//!    `Meest gelezen`, `Advertisement`, `Artikel luisteren`, `Text settings`, ...) and
//!    whose size / link density matches the widget family.
//! 2. **Call-to-action widgets** — the smallest self-contained container around an email
//!    `<input>` or a `Subscribe` / `Sign up` / `Schrijf je in` call to action.
//! 3. **Stand-alone UI buttons** — short `<button>` / `role="button"` labels outside prose
//!    (`Meer info`, `Share`, `Text settings`), while inline glossary buttons inside `<p>`
//!    are kept.
//!
//! It also provides block-level polish shared by the Article adapter: title hoisting,
//! responsive-duplicate removal, and implicit image + caption figure merging.

use crate::ast::{Block, Inline};
use crate::convert::inlines_plain_text;
use crate::dom::{Dom, NodeId, NodeKind};
use crate::metadata::collapse_ws;
use crate::prune::mark_subtree_pruned;

/// Leading-text window inspected for widget labels.
const LEADING_CHARS: usize = 72;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelFamily {
    /// Inline related-article cards and `Read more:` link blocks (link dominated, small).
    Related,
    /// Whole chrome sections headed by a label (`Most popular`, `More from`, `Responses`).
    Section,
    /// Tiny widgets (`Artikel luisteren`, `Advertisement`, `Text settings`) — never prose.
    Widget,
    /// Bare one-word UI labels (`Share`, `Listen`) — at most three words.
    Tiny,
}

/// Lowercase label prefixes. Matching requires a word boundary right after the label.
const LABELS: &[(&str, LabelFamily)] = &[
    // Related / read-more cards.
    ("lees ook", LabelFamily::Related),
    ("lees meer", LabelFamily::Related),
    ("bekijk ook", LabelFamily::Related),
    ("kijk ook", LabelFamily::Related),
    ("luister ook", LabelFamily::Related),
    ("ook interessant", LabelFamily::Related),
    ("gerelateerd", LabelFamily::Related),
    ("meer over dit onderwerp", LabelFamily::Related),
    ("lire aussi", LabelFamily::Related),
    ("à lire aussi", LabelFamily::Related),
    ("a lire aussi", LabelFamily::Related),
    ("mehr zum thema", LabelFamily::Related),
    ("auch interessant", LabelFamily::Related),
    ("weiterlesen", LabelFamily::Related),
    ("read more", LabelFamily::Related),
    ("read also", LabelFamily::Related),
    ("also read", LabelFamily::Related),
    ("related", LabelFamily::Related),
    ("recommended", LabelFamily::Related),
    ("you may also like", LabelFamily::Related),
    ("you might also like", LabelFamily::Related),
    ("don't miss", LabelFamily::Related),
    ("don’t miss", LabelFamily::Related),
    ("more stories", LabelFamily::Related),
    ("more on this", LabelFamily::Related),
    ("part of", LabelFamily::Related),
    ("see all", LabelFamily::Related),
    // Chrome sections.
    ("most popular", LabelFamily::Section),
    ("most read", LabelFamily::Section),
    ("most viewed", LabelFamily::Section),
    ("popular now", LabelFamily::Section),
    ("trending", LabelFamily::Section),
    ("top stories", LabelFamily::Section),
    ("meest gelezen", LabelFamily::Section),
    ("meest bekeken", LabelFamily::Section),
    ("meer weten over", LabelFamily::Section),
    ("meer nieuws", LabelFamily::Section),
    ("more from", LabelFamily::Section),
    ("recommended from medium", LabelFamily::Section),
    ("written by", LabelFamily::Section),
    ("responses (", LabelFamily::Section),
    ("ready for more?", LabelFamily::Section),
    ("discussion about this post", LabelFamily::Section),
    ("about the author", LabelFamily::Section),
    ("over de auteur", LabelFamily::Section),
    ("share this article", LabelFamily::Section),
    ("share this post", LabelFamily::Section),
    ("share this story", LabelFamily::Section),
    ("deel dit artikel", LabelFamily::Section),
    ("subscribe to our newsletter", LabelFamily::Section),
    ("sign up for our newsletter", LabelFamily::Section),
    ("blijf op de hoogte", LabelFamily::Section),
    ("schrijf je in", LabelFamily::Section),
    ("advertiser content", LabelFamily::Section),
    ("sponsored content", LabelFamily::Section),
    // Tiny widgets.
    ("advertisement", LabelFamily::Widget),
    ("advertentie", LabelFamily::Widget),
    ("sponsored", LabelFamily::Widget),
    ("gesponsord", LabelFamily::Widget),
    ("scroll to continue", LabelFamily::Widget),
    ("artikel luisteren", LabelFamily::Widget),
    ("luister naar dit artikel", LabelFamily::Widget),
    ("listen to this article", LabelFamily::Widget),
    ("listen to article", LabelFamily::Widget),
    ("listen", LabelFamily::Tiny),
    ("text settings", LabelFamily::Widget),
    ("member-only story", LabelFamily::Widget),
    ("share", LabelFamily::Tiny),
    ("copy link", LabelFamily::Tiny),
    ("kopieer link", LabelFamily::Tiny),
];

/// Call-to-action labels of newsletter / signup / app promos.
const CTA_LABELS: &[&str] = &[
    "subscribe",
    "subscribe now",
    "subscribe for free",
    "sign up",
    "sign up now",
    "sign up for free",
    "get started",
    "join now",
    "get the app",
    "open in app",
    "schrijf je in",
    "schrijf je hier in",
    "inschrijven",
    "abonneer",
    "abonneer nu",
    "abonneren",
    "word abonnee",
    "ontdek het hier",
    "download de app",
];

/// Prunes label-led widgets, CTA / email-capture widgets, and stand-alone UI buttons
/// inside `root`.
pub(crate) fn prune_reader_eyesores(
    dom: &Dom,
    root: NodeId,
    pruned: &mut [bool],
    stripped: &mut usize,
) {
    prune_label_led_blocks(dom, root, pruned, stripped);
    prune_cta_widgets(dom, root, pruned, stripped);
    prune_standalone_ui_buttons(dom, root, pruned, stripped);
}

// ---------------------------------------------------------------------------
// 1. Label-led blocks
// ---------------------------------------------------------------------------

fn prune_label_led_blocks(dom: &Dom, root: NodeId, pruned: &mut [bool], stripped: &mut usize) {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if pruned[id.0] {
            continue;
        }
        let Some(tag) = dom.tag(id) else {
            for &c in dom.children(id).iter().rev() {
                stack.push(c);
            }
            continue;
        };

        if is_candidate_container(tag) && !is_protected(dom, id) {
            let lead = leading_text(dom, id, pruned);
            let family = match_label(&lead).or_else(|| {
                accessible_label(dom, id)
                    .as_deref()
                    .and_then(match_label)
                    .map(|_| LabelFamily::Section)
            });
            if let Some(family) = family
                && label_block_qualifies(dom, id, tag, family, pruned)
            {
                mark_subtree_pruned(dom, id, pruned, stripped);
                continue;
            }
        }

        // Heading-led sibling runs: `<h3>Related</h3><ul>…</ul>` directly inside a body.
        if matches!(tag, "h2" | "h3" | "h4") && !pruned[id.0] {
            prune_heading_led_run(dom, id, pruned, stripped);
            if pruned[id.0] {
                continue;
            }
        }

        for &c in dom.children(id).iter().rev() {
            stack.push(c);
        }
    }
}

/// The accessible name of a landmark-ish container (`aria-label`, or the text of the
/// `aria-labelledby` target when it lives inside the container — VRT renders
/// `<section aria-labelledby=x><h2 id=x class=sr-only>Lees ook</h2>…`). Visually-hidden
/// headings are pruned by stage 1, so the leading-text probe alone misses these.
fn accessible_label(dom: &Dom, id: NodeId) -> Option<String> {
    if !matches!(dom.tag(id), Some("section" | "aside" | "nav" | "div")) {
        return None;
    }
    if let Some(label) = dom.attr(id, "aria-label") {
        let label = collapse_ws(label);
        return (!label.is_empty()).then_some(label);
    }
    let target = dom.attr(id, "aria-labelledby")?.split_whitespace().next()?;
    let mut stack: Vec<(NodeId, u8)> = vec![(id, 0)];
    while let Some((nid, depth)) = stack.pop() {
        if nid != id && dom.id_attr(nid) == Some(target) {
            let text = collapse_ws(&dom.text_content(nid, None));
            return (!text.is_empty()).then_some(text);
        }
        if depth < 4 {
            for &c in dom.children(nid) {
                if dom.tag(c).is_some() {
                    stack.push((c, depth + 1));
                }
            }
        }
    }
    None
}

fn is_candidate_container(tag: &str) -> bool {
    matches!(
        tag,
        "div" | "section" | "aside" | "a" | "p" | "ul" | "ol" | "li" | "span" | "header" | "footer"
    )
}

fn is_protected(dom: &Dom, id: NodeId) -> bool {
    matches!(dom.tag(id), Some("html" | "body" | "main" | "article"))
        || dom
            .attr(id, "role")
            .is_some_and(|r| r.eq_ignore_ascii_case("main"))
}

fn label_block_qualifies(
    dom: &Dom,
    id: NodeId,
    tag: &str,
    family: LabelFamily,
    pruned: &[bool],
) -> bool {
    let stats = TextStats::collect(dom, id, pruned);
    if stats.has_h1 || stats.has_rich_media {
        return false;
    }
    match family {
        LabelFamily::Related => {
            stats.words <= 70
                && stats.max_para_words < 45
                && stats.link_chars * 2 >= stats.chars.saturating_sub(stats.label_slack())
        }
        LabelFamily::Section => {
            !matches!(tag, "p" | "span" | "a")
                && stats.words <= 600
                && stats.max_para_words < 50
                && stats.long_paragraphs < 3
        }
        LabelFamily::Widget => {
            !matches!(tag, "p" | "li") && stats.words <= 14 && stats.max_para_words < 8
        }
        LabelFamily::Tiny => !matches!(tag, "p" | "li") && stats.words <= 3,
    }
}

/// Prunes `<h2–h4>` labelled `Related` / `Most popular` / ... plus the following sibling
/// blocks up to the next heading, when the heading is not wrapped in its own container.
fn prune_heading_led_run(dom: &Dom, heading: NodeId, pruned: &mut [bool], stripped: &mut usize) {
    let text = collapse_ws(&dom.text_content(heading, Some(pruned))).to_lowercase();
    let Some(family) = match_label(&text) else {
        return;
    };
    if matches!(family, LabelFamily::Widget | LabelFamily::Tiny)
        || text.split_whitespace().count() > 6
    {
        return;
    }
    let Some(parent) = dom.parent(heading) else {
        return;
    };
    let siblings = dom.children(parent);
    let Some(pos) = siblings.iter().position(|&c| c == heading) else {
        return;
    };
    let mut run = vec![heading];
    for &sib in &siblings[pos + 1..] {
        if pruned[sib.0] {
            continue;
        }
        match &dom.nodes[sib.0].kind {
            NodeKind::Text(t) if t.trim().is_empty() => continue,
            NodeKind::Element(e)
                if matches!(e.tag.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") =>
            {
                break;
            }
            NodeKind::Element(_) => run.push(sib),
            _ => break,
        }
        if run.len() > 3 {
            break;
        }
    }
    if run.len() < 2 {
        return;
    }
    let mut words = 0usize;
    let mut chars = 0usize;
    let mut link_chars = 0usize;
    for &n in &run[1..] {
        let st = TextStats::collect(dom, n, pruned);
        if st.has_h1 || st.has_rich_media || st.max_para_words >= 45 {
            return;
        }
        words += st.words;
        chars += st.chars;
        link_chars += st.link_chars;
    }
    let ok = match family {
        LabelFamily::Related => words <= 120 && link_chars * 2 >= chars,
        LabelFamily::Section => words <= 400,
        LabelFamily::Widget | LabelFamily::Tiny => false,
    };
    if ok {
        for n in run {
            mark_subtree_pruned(dom, n, pruned, stripped);
        }
    }
}

fn match_label(lead: &str) -> Option<LabelFamily> {
    let lower = lead.to_lowercase();
    let mut best: Option<(usize, LabelFamily)> = None;
    for &(label, family) in LABELS {
        if let Some(rest) = lower.strip_prefix(label) {
            // Boundary: end, punctuation/space, or a glued-on capitalised card title
            // (`Lees ookEuropees continent…`) in the original casing.
            let orig_next = lead
                .get(label.len()..)
                .and_then(|s| s.chars().next())
                .or_else(|| rest.chars().next());
            let boundary = match orig_next {
                None => true,
                Some(c) => !c.is_alphanumeric() || c.is_uppercase() || c.is_ascii_digit(),
            };
            if boundary && best.is_none_or(|(len, _)| label.len() > len) {
                best = Some((label.len(), family));
            }
        }
    }
    best.map(|(_, f)| f)
}

/// Collects the first [`LEADING_CHARS`] characters of visible text, inserting spaces at
/// block boundaries.
fn leading_text(dom: &Dom, id: NodeId, pruned: &[bool]) -> String {
    let mut out = String::new();
    let mut stack = vec![id];
    while let Some(nid) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        match &dom.nodes[nid.0].kind {
            NodeKind::Text(t) => {
                out.push_str(t);
                if out.len() >= LEADING_CHARS * 2 {
                    break;
                }
            }
            NodeKind::Element(e) => {
                if is_block_tag(&e.tag) && !out.ends_with(' ') {
                    out.push(' ');
                }
                for &c in dom.children(nid).iter().rev() {
                    stack.push(c);
                }
            }
            _ => {}
        }
    }
    let collapsed = collapse_ws(&out);
    match collapsed.char_indices().nth(LEADING_CHARS) {
        Some((idx, _)) => collapsed[..idx].to_owned(),
        None => collapsed,
    }
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "div"
            | "p"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "aside"
            | "li"
            | "ul"
            | "ol"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "figure"
            | "figcaption"
            | "blockquote"
            | "br"
            | "hr"
            | "table"
            | "tr"
            | "td"
            | "th"
    )
}

#[derive(Default)]
struct TextStats {
    words: usize,
    chars: usize,
    link_chars: usize,
    max_para_words: usize,
    long_paragraphs: usize,
    has_h1: bool,
    has_rich_media: bool,
    label_chars: usize,
}

impl TextStats {
    fn collect(dom: &Dom, root: NodeId, pruned: &[bool]) -> Self {
        let mut st = Self::default();
        let mut stack = vec![(root, false)];
        while let Some((nid, in_link)) = stack.pop() {
            if pruned[nid.0] {
                continue;
            }
            match &dom.nodes[nid.0].kind {
                NodeKind::Text(t) => {
                    let c = t.chars().filter(|c| !c.is_whitespace()).count();
                    st.chars += c;
                    st.words += t.split_whitespace().count();
                    if in_link {
                        st.link_chars += c;
                    } else if st.label_chars == 0 {
                        st.label_chars = c;
                    }
                }
                NodeKind::Element(e) => {
                    match e.tag.as_str() {
                        "h1" => st.has_h1 = true,
                        "pre" | "table" | "blockquote" | "video" | "iframe" | "math" => {
                            st.has_rich_media = true;
                        }
                        "p" => {
                            let w = dom
                                .text_content(nid, Some(pruned))
                                .split_whitespace()
                                .count();
                            st.max_para_words = st.max_para_words.max(w);
                            if w >= 25 {
                                st.long_paragraphs += 1;
                            }
                        }
                        _ => {}
                    }
                    let link = in_link || e.tag == "a";
                    for &c in dom.children(nid).iter().rev() {
                        stack.push((c, link));
                    }
                }
                _ => {}
            }
        }
        st
    }

    /// Non-link characters attributable to the leading label itself (`Lees ook`).
    fn label_slack(&self) -> usize {
        self.label_chars.min(24)
    }
}

// ---------------------------------------------------------------------------
// 2. Call-to-action / email capture widgets
// ---------------------------------------------------------------------------

fn prune_cta_widgets(dom: &Dom, root: NodeId, pruned: &mut [bool], stripped: &mut usize) {
    let mut triggers = Vec::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if pruned[id.0] {
            continue;
        }
        if is_cta_trigger(dom, id, pruned) {
            triggers.push(id);
            continue;
        }
        for &c in dom.children(id).iter().rev() {
            stack.push(c);
        }
    }

    for trigger in triggers {
        if pruned[trigger.0] {
            continue;
        }
        let trigger_words = dom
            .text_content(trigger, Some(pruned))
            .split_whitespace()
            .count();
        let mut candidate = trigger;
        let mut inside_prose = false;
        let mut cur = dom.parent(trigger);
        while let Some(anc) = cur {
            if is_protected(dom, anc) {
                break;
            }
            let st = TextStats::collect(dom, anc, pruned);
            if dom.tag(anc) == Some("p") && st.words > trigger_words + 6 {
                inside_prose = true;
                break;
            }
            if st.has_h1 || st.has_rich_media || st.words > 90 || st.long_paragraphs >= 3 {
                break;
            }
            if st.max_para_words >= 50 {
                break;
            }
            candidate = anc;
            cur = dom.parent(anc);
        }
        if !inside_prose {
            mark_subtree_pruned(dom, candidate, pruned, stripped);
        }
    }
}

fn is_cta_trigger(dom: &Dom, id: NodeId, pruned: &[bool]) -> bool {
    match dom.tag(id) {
        Some("input") => {
            let ty = dom.attr(id, "type").unwrap_or("text").to_ascii_lowercase();
            if ty == "email" {
                return true;
            }
            if ty != "text" {
                return false;
            }
            ["placeholder", "name", "aria-label", "id"].iter().any(|a| {
                dom.attr(id, a)
                    .is_some_and(|v| v.to_ascii_lowercase().contains("mail"))
            })
        }
        Some("button" | "a") => {
            let text = collapse_ws(&dom.text_content(id, Some(pruned)))
                .trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase();
            CTA_LABELS.contains(&text.as_str())
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// 3. Stand-alone UI buttons
// ---------------------------------------------------------------------------

fn prune_standalone_ui_buttons(dom: &Dom, root: NodeId, pruned: &mut [bool], stripped: &mut usize) {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if pruned[id.0] {
            continue;
        }
        // `<span role="button">` is usually an inline popover trigger around real text (author
        // names in bylines); only real buttons and block-level `div[role=button]` qualify.
        let is_button = dom.tag(id) == Some("button")
            || (dom.tag(id) == Some("div")
                && dom
                    .attr(id, "role")
                    .is_some_and(|r| r.eq_ignore_ascii_case("button")));
        if is_button && !is_inside_prose(dom, id) {
            let st = TextStats::collect(dom, id, pruned);
            let has_media = subtree_has_media(dom, id, pruned);
            if !has_media && !st.has_rich_media && st.words <= 4 {
                mark_subtree_pruned(dom, id, pruned, stripped);
                continue;
            }
        }
        for &c in dom.children(id).iter().rev() {
            stack.push(c);
        }
    }
}

fn is_inside_prose(dom: &Dom, id: NodeId) -> bool {
    let mut cur = dom.parent(id);
    while let Some(p) = cur {
        match dom.tag(p) {
            Some(
                "p" | "li" | "td" | "th" | "dd" | "dt" | "blockquote" | "figcaption" | "h1" | "h2"
                | "h3" | "h4" | "h5" | "h6" | "summary",
            ) => return true,
            Some("div" | "section" | "article" | "main" | "body" | "header" | "footer") => {
                return false;
            }
            _ => {}
        }
        cur = dom.parent(p);
    }
    false
}

fn subtree_has_media(dom: &Dom, root: NodeId, pruned: &[bool]) -> bool {
    let mut stack = vec![root];
    while let Some(nid) = stack.pop() {
        if pruned[nid.0] {
            continue;
        }
        if matches!(
            dom.tag(nid),
            Some("img" | "picture" | "video" | "figure" | "audio")
        ) {
            return true;
        }
        stack.extend(dom.children(nid).iter().copied());
    }
    false
}

// ---------------------------------------------------------------------------
// Block-level polish
// ---------------------------------------------------------------------------

/// Moves the article `# Title` to the top when a hero figure precedes it in DOM order
/// (CSS `order:` / flex layouts such as VRT NWS often place the hero image before `<h1>`).
/// Pure-text editorial kickers / eyebrows ahead of `<h1>` are preserved in place so GPUI
/// Reader Mode can lift them cleanly above the article header.
pub(crate) fn hoist_title_heading(blocks: &mut Vec<Block>) {
    let Some(h1_idx) = blocks
        .iter()
        .position(|b| matches!(b, Block::Heading { level: 1, .. }))
    else {
        return;
    };
    if h1_idx == 0 || h1_idx > 4 {
        return;
    }
    let has_leading_media = blocks[..h1_idx].iter().any(|b| match b {
        Block::Figure { .. } => true,
        Block::Paragraph(inl) => is_image_only(inl),
        _ => false,
    });
    if !has_leading_media {
        return;
    }
    let preamble_ok = blocks[..h1_idx].iter().all(|b| match b {
        Block::Figure { .. } => true,
        Block::Paragraph(inl) => {
            is_image_only(inl) || inlines_plain_text(inl).split_whitespace().count() <= 12
        }
        _ => false,
    });
    if !preamble_ok {
        return;
    }
    let title = blocks.remove(h1_idx);
    let preamble: Vec<Block> = blocks.drain(..h1_idx).collect();
    let (media, text): (Vec<Block>, Vec<Block>) = preamble.into_iter().partition(|b| match b {
        Block::Figure { .. } => true,
        Block::Paragraph(inl) => is_image_only(inl),
        _ => false,
    });
    let mut head = Vec::with_capacity(1 + media.len() + text.len());
    head.push(title);
    head.extend(text);
    head.extend(media);
    blocks.splice(0..0, head);
}

/// Drops blocks that exactly repeat the previous block (responsive duplicate standfirsts,
/// captions, author cards and CTA links rendered once per breakpoint).
pub(crate) fn dedupe_consecutive_blocks(blocks: &mut Vec<Block>, stripped: &mut usize) {
    let mut out: Vec<Block> = Vec::with_capacity(blocks.len());
    for block in blocks.drain(..) {
        let dup = match (out.last(), &block) {
            (Some(Block::Paragraph(prev)), Block::Paragraph(cur)) => {
                let a = collapse_ws(&inlines_plain_text(prev));
                !a.is_empty()
                    && a.split_whitespace().count() >= 2
                    && a == collapse_ws(&inlines_plain_text(cur))
            }
            (Some(Block::Figure { src: a, .. }), Block::Figure { src: b, .. }) => a == b,
            // Caption rendered both inside the figure and again below it.
            (
                Some(Block::Figure {
                    caption: Some(cap), ..
                }),
                Block::Paragraph(cur),
            ) => {
                let a = collapse_ws(&inlines_plain_text(cap));
                !a.is_empty() && a == collapse_ws(&inlines_plain_text(cur))
            }
            _ => false,
        };
        if dup {
            *stripped += 1;
        } else {
            out.push(block);
        }
    }
    *blocks = out;
}

/// Merges an image-only paragraph followed by a credit / caption paragraph into a
/// `Block::Figure` (hero images rendered as `<div><img></div><div class="caption">`).
pub(crate) fn merge_implicit_figures(blocks: &mut Vec<Block>) {
    let mut out: Vec<Block> = Vec::with_capacity(blocks.len());
    let mut iter = std::mem::take(blocks).into_iter().peekable();
    while let Some(block) = iter.next() {
        if let Block::Paragraph(inl) = &block
            && let Some((src, alt, title)) = single_image(inl)
        {
            let caption = match iter.peek() {
                Some(Block::Paragraph(cap)) if looks_like_caption(cap) => Some(cap.clone()),
                _ => None,
            };
            if caption.is_some() {
                iter.next();
            }
            out.push(Block::Figure {
                src,
                alt,
                title,
                caption,
            });
            continue;
        }
        out.push(block);
    }
    *blocks = out;
}

fn is_image_only(inlines: &[Inline]) -> bool {
    !inlines.is_empty()
        && inlines.iter().all(|i| match i {
            Inline::Image { .. } => true,
            Inline::Link { content, .. } => is_image_only(content),
            Inline::Text(t) => t.trim().is_empty(),
            Inline::SoftBreak | Inline::HardBreak => true,
            _ => false,
        })
}

/// Returns the best image of an image-only paragraph whose images are all renditions of
/// the same picture (identical alt text), preferring a linked full-size original.
fn single_image(inlines: &[Inline]) -> Option<(String, String, Option<String>)> {
    if !is_image_only(inlines) {
        return None;
    }
    let mut images = Vec::new();
    let mut link_target: Option<&str> = None;
    collect_images(inlines, &mut images, &mut link_target);
    let (src, alt, title) = images.last()?.clone();
    if images.iter().any(|(_, a, _)| *a != alt) {
        return None;
    }
    let src = match link_target {
        Some(href) if is_image_url(href) => href.to_owned(),
        _ => src,
    };
    Some((src, alt, title))
}

fn collect_images<'a>(
    inlines: &'a [Inline],
    out: &mut Vec<(String, String, Option<String>)>,
    link: &mut Option<&'a str>,
) {
    for i in inlines {
        match i {
            Inline::Image { src, alt, title } => {
                out.push((src.clone(), alt.clone(), title.clone()))
            }
            Inline::Link { href, content, .. } => {
                *link = Some(href.as_str());
                collect_images(content, out, link);
            }
            _ => {}
        }
    }
}

fn is_image_url(href: &str) -> bool {
    let path = href
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    [".jpg", ".jpeg", ".png", ".webp", ".gif", ".avif"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

fn looks_like_caption(inlines: &[Inline]) -> bool {
    let text = collapse_ws(&inlines_plain_text(inlines));
    let words = text.split_whitespace().count();
    if words == 0 || words > 60 {
        return false;
    }
    let lower = text.to_lowercase();
    const MARKERS: &[&str] = &[
        "©",
        "(c) ",
        "credit:",
        "photo:",
        "photograph:",
        "image:",
        "illustration:",
        "foto:",
        "foto's:",
        "beeld:",
        "afbeelding:",
        "bron:",
        "source:",
        "getty images",
        "reuters",
        "belga",
        "afp",
        "ap photo",
        "shutterstock",
    ];
    MARKERS.iter().any(|m| lower.contains(m))
        || inlines.iter().all(|i| {
            matches!(i, Inline::Emphasis(_)) || matches!(i, Inline::Text(t) if t.trim().is_empty())
        })
}
