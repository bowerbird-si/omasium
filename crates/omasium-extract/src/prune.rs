//! Stage 1: Visibility, security, prompt-injection, and cross-origin frame pruning
//! (`docs/reader.md` §2 Stage 1).

use crate::ast::{ExtractOptions, OmittedFrame};
use crate::dom::{Dom, NodeId, NodeKind};
use crate::url_hygiene::detect_cross_origin_frame;
use std::collections::HashMap;
use url::Url;

/// Result of Stage 1 visibility & security pruning over the arena DOM.
#[derive(Clone, Debug)]
pub struct PruneResult {
    /// Parallel bitset indexed by `NodeId.0`: `true` means node (and its subtree) is pruned.
    pub pruned: Vec<bool>,
    /// Cross-origin `<iframe>` nodes indexed by `NodeId` -> `OmittedFrame`.
    pub cross_origin_frames: HashMap<NodeId, OmittedFrame>,
    /// Ordered list of omitted cross-origin frames for `ExtractionReport`.
    pub omitted_frames: Vec<OmittedFrame>,
    pub stripped_nodes: usize,
    pub stripped_hidden_nodes: usize,
}

/// Runs Stage 1 visibility & security pruning in a single O(N) pass.
#[must_use]
pub fn prune_dom(dom: &Dom, options: &ExtractOptions, base_url: Option<&Url>) -> PruneResult {
    let mut pruned = vec![false; dom.len()];
    let mut cross_origin_frames = HashMap::new();
    let mut omitted_frames = Vec::new();
    let mut stripped_nodes = 0usize;
    let mut stripped_hidden_nodes = 0usize;

    prune_walk(
        dom,
        dom.root,
        false,
        options,
        base_url,
        &mut pruned,
        &mut cross_origin_frames,
        &mut omitted_frames,
        &mut stripped_nodes,
        &mut stripped_hidden_nodes,
    );

    PruneResult {
        pruned,
        cross_origin_frames,
        omitted_frames,
        stripped_nodes,
        stripped_hidden_nodes,
    }
}

#[allow(clippy::too_many_arguments)]
fn prune_walk(
    dom: &Dom,
    id: NodeId,
    inside_main_or_article: bool,
    options: &ExtractOptions,
    base_url: Option<&Url>,
    pruned: &mut [bool],
    cross_origin_frames: &mut HashMap<NodeId, OmittedFrame>,
    omitted_frames: &mut Vec<OmittedFrame>,
    stripped_nodes: &mut usize,
    stripped_hidden_nodes: &mut usize,
) {
    if pruned[id.0] {
        return;
    }

    if let NodeKind::Element(elem) = &dom.nodes[id.0].kind {
        let tag = elem.tag.as_str();

        // Preserve MathJax `<script type="math/tex">` so Stage 3 can recover TeX cleanly.
        if tag == "script" && is_math_tex_script(dom, id) {
            return;
        }

        // Preserve KaTeX `<math>` / `<annotation>` even though KaTeX sometimes wraps aria-hidden on `.katex-html`.
        if tag == "script"
            || tag == "style"
            || tag == "noscript"
            || tag == "template"
            || tag == "head"
            || tag == "canvas"
            || tag == "object"
            || tag == "embed"
            || tag == "svg"
            || tag == "meta"
            || tag == "link"
            || tag == "select"
            || tag == "option"
            || tag == "datalist"
            || tag == "textarea"
        {
            mark_subtree_pruned(dom, id, pruned, stripped_nodes);
            return;
        }

        // Cross-origin `<iframe>`: never silently flatten; record explicit omission marker.
        if tag == "iframe" {
            if let Some(src) = dom.attr(id, "src")
                && let Some((origin, resolved_src)) = detect_cross_origin_frame(src, base_url)
            {
                let frame = OmittedFrame {
                    origin,
                    src: resolved_src,
                };
                cross_origin_frames.insert(id, frame.clone());
                omitted_frames.push(frame);
                return;
            }
            mark_subtree_pruned(dom, id, pruned, stripped_nodes);
            return;
        }

        // KaTeX `.katex-html` and MathJax `.mjx-assistive-mml` duplicate math text — always prune them
        // while keeping `.katex-mathml` / `<annotation encoding="application/x-tex">`.
        if dom.has_class(id, "katex-html") || dom.has_class(id, "mjx-assistive-mml") {
            mark_subtree_pruned(dom, id, pruned, stripped_nodes);
            return;
        }

        // Preserve MediaWiki / KaTeX MathML annotation containers even when styled `display:none`
        // or `aria-hidden` so Stage 3 can recover clean TeX from `<annotation encoding="application/x-tex">`.
        if is_preserved_mathml_container(dom, id) {
            return;
        }

        // Prune MediaWiki fallback math images when their enclosing `.mwe-math-element` already
        // contains a MathML `<math>`/`<annotation>` source so formulas are never duplicated.
        if (dom.has_class(id, "mwe-math-fallback-image-inline")
            || dom.has_class(id, "mwe-math-fallback-image-display"))
            && has_sibling_mathml_annotation(dom, id)
        {
            mark_subtree_pruned(dom, id, pruned, stripped_nodes);
            return;
        }

        // Hidden / zero-area / prompt-injection visibility pruning.
        if is_hidden_or_prompt_injection(dom, id) {
            let before = *stripped_nodes;
            mark_subtree_pruned(dom, id, pruned, stripped_nodes);
            *stripped_hidden_nodes += *stripped_nodes - before;
            return;
        }

        // Prune SVG/icon-only `<button>` elements (zero visible text, purely graphical chrome).
        if tag == "button" && is_icon_only_button(dom, id) {
            mark_subtree_pruned(dom, id, pruned, stripped_nodes);
            return;
        }

        // Offscreen skip links, explicit modal dialogs, and overlay/cookie banners outside `<main>`/`<article>`.
        if is_offscreen_skip_link(dom, id)
            || (!options.include_dialogs && is_explicit_modal_dialog(dom, id))
            || (!options.include_dialogs
                && !inside_main_or_article
                && is_overlay_or_cookie_dialog(dom, id))
        {
            let before = *stripped_nodes;
            mark_subtree_pruned(dom, id, pruned, stripped_nodes);
            *stripped_hidden_nodes += *stripped_nodes - before;
            return;
        }

        // User-supplied per-site `reader.strip` CSS selectors.
        if options
            .extra_strip_selectors
            .iter()
            .any(|sel| dom.matches_simple_selector(id, sel))
        {
            mark_subtree_pruned(dom, id, pruned, stripped_nodes);
            return;
        }

        let now_inside_main = inside_main_or_article
            || tag == "main"
            || tag == "article"
            || dom.attr(id, "role") == Some("main");

        let children = dom.children(id).to_vec();
        for child in children {
            prune_walk(
                dom,
                child,
                now_inside_main,
                options,
                base_url,
                pruned,
                cross_origin_frames,
                omitted_frames,
                stripped_nodes,
                stripped_hidden_nodes,
            );
        }
        return;
    }

    let children = dom.children(id).to_vec();
    for child in children {
        prune_walk(
            dom,
            child,
            inside_main_or_article,
            options,
            base_url,
            pruned,
            cross_origin_frames,
            omitted_frames,
            stripped_nodes,
            stripped_hidden_nodes,
        );
    }
}

pub(crate) fn mark_subtree_pruned(
    dom: &Dom,
    root: NodeId,
    pruned: &mut [bool],
    stripped_nodes: &mut usize,
) {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !pruned[id.0] {
            pruned[id.0] = true;
            *stripped_nodes += 1;
            for &child in dom.children(id) {
                stack.push(child);
            }
        }
    }
}

pub(crate) fn is_math_tex_script(dom: &Dom, id: NodeId) -> bool {
    dom.attr(id, "type").is_some_and(|t| {
        let lower = t.to_ascii_lowercase();
        lower.starts_with("math/tex")
    })
}

pub(crate) fn is_node_explicitly_hidden(dom: &Dom, id: NodeId) -> bool {
    is_hidden_or_prompt_injection(dom, id) || is_offscreen_skip_link(dom, id)
}

fn is_preserved_mathml_container(dom: &Dom, id: NodeId) -> bool {
    dom.has_class(id, "katex-mathml")
        || dom.has_class(id, "mwe-math-mathml-a11y")
        || dom.has_class(id, "mwe-math-mathml-inline")
        || dom.has_class(id, "mwe-math-mathml-display")
        || dom.tag(id) == Some("math")
}

fn has_sibling_mathml_annotation(dom: &Dom, id: NodeId) -> bool {
    let mut cur = dom.parent(id);
    let mut hops = 0usize;
    while let Some(p) = cur {
        hops += 1;
        if hops > 4 {
            break;
        }
        if dom.has_class(p, "mwe-math-element") {
            return dom.find_first_tag(p, "math").is_some()
                || dom.find_first_tag(p, "annotation").is_some();
        }
        cur = dom.parent(p);
    }
    false
}

fn is_icon_only_button(dom: &Dom, id: NodeId) -> bool {
    let mut has_icon_child = false;
    let mut stack = dom.children(id).to_vec();
    while let Some(nid) = stack.pop() {
        match &dom.nodes[nid.0].kind {
            NodeKind::Text(t) => {
                let cleaned = t.trim();
                if !cleaned.is_empty()
                    && !cleaned.chars().all(|c| {
                        c.is_whitespace() || matches!(c, '×' | '✕' | '✖' | '☰' | '⋯' | '⋮')
                    })
                {
                    return false;
                }
            }
            NodeKind::Element(e) => {
                if matches!(e.tag.as_str(), "svg" | "path" | "use" | "i") {
                    has_icon_child = true;
                    continue;
                }
                if e.tag == "img" {
                    let alt = dom.attr(nid, "alt").unwrap_or("").trim();
                    if !alt.is_empty() {
                        return false;
                    }
                    has_icon_child = true;
                    continue;
                }
                for &c in dom.children(nid) {
                    stack.push(c);
                }
            }
            _ => {}
        }
    }
    has_icon_child
}

fn is_truthy_hidden_attr(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "" | "1" | "true" | "yes"
    )
}

fn is_hidden_or_prompt_injection(dom: &Dom, id: NodeId) -> bool {
    if dom.has_attr(id, "hidden") || dom.has_attr(id, "inert") {
        return true;
    }

    // Alpine.js `x-cloak` panels stay hidden until hydration (dropdowns, settings menus).
    if dom.has_attr(id, "x-cloak") {
        return true;
    }

    if dom.attr(id, "class").is_some_and(is_utility_hidden_class) {
        return true;
    }

    if dom
        .attr(id, "aria-hidden")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        // Exception: KaTeX/MediaWiki put `aria-hidden` on visual spans, never prune preserved MathML.
        if !is_preserved_mathml_container(dom, id) {
            return true;
        }
    }

    if dom
        .attr(id, "data-omasium-hidden")
        .is_some_and(is_truthy_hidden_attr)
    {
        return true;
    }

    if let Some(bbox) = dom.attr(id, "data-omasium-bbox") {
        let dims: Vec<f64> = bbox
            .split(',')
            .filter_map(|p| p.trim().parse::<f64>().ok())
            .collect();
        if dims.len() == 4 && (dims[2] <= 0.0 || dims[3] <= 0.0) {
            return true;
        }
    }

    if let Some(style) = dom.attr(id, "style")
        && is_hidden_inline_style(style)
    {
        return true;
    }

    false
}

/// Inspects inline CSS declarations for hidden visibility and adversarial
/// prompt-injection hiding techniques (`docs/reader.md` §2 & §7).
#[must_use]
pub fn is_hidden_inline_style(style: &str) -> bool {
    let mut width_px: Option<f64> = None;
    let mut height_px: Option<f64> = None;
    let mut overflow_hidden = false;
    let mut fg_color: Option<String> = None;
    let mut bg_color: Option<String> = None;

    for decl in style.split(';') {
        let Some((raw_prop, raw_val)) = decl.split_once(':') else {
            continue;
        };
        let prop = raw_prop.trim().to_ascii_lowercase();
        let val = raw_val
            .split("!important")
            .next()
            .unwrap_or(raw_val)
            .trim()
            .to_ascii_lowercase();
        if val.is_empty() {
            continue;
        }

        match prop.as_str() {
            "display" if val == "none" => return true,
            "visibility" if val == "hidden" || val == "collapse" => return true,
            "opacity" => {
                if let Ok(op) = val.parse::<f64>()
                    && op <= 0.01
                {
                    return true;
                }
            }
            "font-size" => {
                if let Some(px) = parse_css_len_px(&val)
                    && px <= 1.0
                {
                    return true;
                }
            }
            "width" | "max-width" => {
                if let Some(px) = parse_css_len_px(&val) {
                    if px == 0.0 {
                        return true;
                    }
                    width_px = Some(px);
                }
            }
            "height" | "max-height" => {
                if let Some(px) = parse_css_len_px(&val) {
                    if px == 0.0 {
                        return true;
                    }
                    height_px = Some(px);
                }
            }
            "overflow" if val == "hidden" || val == "clip" => {
                overflow_hidden = true;
            }
            "clip" if val.contains("rect(0") || val.contains("rect(1px") => {
                return true;
            }
            "clip-path" if val.contains("inset(50%") || val.contains("inset(100%") => {
                return true;
            }
            "text-indent" | "left" | "top" => {
                if let Some(px) = parse_css_len_px(&val)
                    && px <= -999.0
                {
                    return true;
                }
            }
            "color" => {
                if val == "transparent" || is_zero_alpha_rgba(&val) {
                    return true;
                }
                fg_color = normalize_css_color(&val);
            }
            "background" | "background-color" => {
                bg_color = normalize_css_color(&val);
            }
            _ => {}
        }
    }

    // 1x1 tiny clipped box (classic prompt-injection / sr-only trick).
    if let (Some(w), Some(h)) = (width_px, height_px)
        && w <= 2.0
        && h <= 2.0
        && overflow_hidden
    {
        return true;
    }

    // Same foreground & background color (e.g. white-on-white hidden text).
    if let (Some(fg), Some(bg)) = (fg_color, bg_color)
        && fg == bg
    {
        return true;
    }

    false
}

fn parse_css_len_px(val: &str) -> Option<f64> {
    if val == "0" {
        return Some(0.0);
    }
    let trimmed = val
        .strip_suffix("px")
        .or_else(|| val.strip_suffix("pt"))
        .or_else(|| val.strip_suffix("em"))
        .or_else(|| val.strip_suffix("rem"))?;
    trimmed.trim().parse::<f64>().ok()
}

fn is_zero_alpha_rgba(val: &str) -> bool {
    let Some(inner) = val
        .strip_prefix("rgba(")
        .or_else(|| val.strip_prefix("hsla("))
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    inner
        .rsplit(',')
        .next()
        .and_then(|a| a.trim().parse::<f64>().ok())
        .is_some_and(|alpha| alpha <= 0.01)
}

fn normalize_css_color(raw: &str) -> Option<String> {
    // Take first token for shorthand `background: #fff none`.
    let token = raw.split_whitespace().next()?.trim();
    match token {
        "white" | "#fff" | "#ffffff" | "rgb(255,255,255)" => Some("#ffffff".to_owned()),
        "black" | "#000" | "#000000" | "rgb(0,0,0)" => Some("#000000".to_owned()),
        other if other.starts_with('#') && other.len() == 4 => {
            let bytes = other.as_bytes();
            Some(format!(
                "#{0}{0}{1}{1}{2}{2}",
                bytes[1] as char, bytes[2] as char, bytes[3] as char
            ))
        }
        other if other.starts_with('#') && other.len() == 7 => Some(other.to_owned()),
        _ => {
            // Handle `rgb(255, 255, 255)` with internal spaces.
            let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
            if compact == "rgb(255,255,255)" {
                Some("#ffffff".to_owned())
            } else if compact == "rgb(0,0,0)" {
                Some("#000000".to_owned())
            } else {
                None
            }
        }
    }
}

/// Tailwind / Bootstrap utility classes that hide an element at every breakpoint
/// (`hidden`, `d-none`, `invisible`) without a responsive display override such as
/// `md:block` / `sm:flex` / `d-md-block`.
fn is_utility_hidden_class(cls: &str) -> bool {
    let mut hidden = false;
    for tok in cls.split_whitespace() {
        match tok {
            "hidden" | "d-none" | "invisible" => hidden = true,
            _ => {
                let shown_at_breakpoint = tok.contains(':')
                    && [
                        "block",
                        "flex",
                        "inline",
                        "inline-block",
                        "inline-flex",
                        "grid",
                        "table",
                        "contents",
                        "visible",
                    ]
                    .iter()
                    .any(|d| tok.rsplit(':').next() == Some(*d));
                let bootstrap_shown = tok.starts_with("d-")
                    && tok.matches('-').count() == 2
                    && !tok.ends_with("-none");
                if shown_at_breakpoint || bootstrap_shown {
                    return false;
                }
            }
        }
    }
    hidden
}

fn is_offscreen_skip_link(dom: &Dom, id: NodeId) -> bool {
    const SKIP_CLASSES: &[&str] = &[
        "sr-only",
        "visually-hidden",
        "skip-link",
        "skip-to-content",
        "js-skip-to-content",
        "screen-reader-text",
    ];
    if let Some(cls) = dom.attr(id, "class")
        && cls
            .split_whitespace()
            .any(|tok| SKIP_CLASSES.iter().any(|s| tok.eq_ignore_ascii_case(s)))
    {
        return true;
    }
    false
}

fn is_explicit_modal_dialog(dom: &Dom, id: NodeId) -> bool {
    if let Some(role) = dom.attr(id, "role")
        && (role.eq_ignore_ascii_case("dialog") || role.eq_ignore_ascii_case("alertdialog"))
    {
        return true;
    }
    if dom
        .attr(id, "aria-modal")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"))
    {
        return true;
    }
    dom.tag(id) == Some("dialog")
}

fn is_overlay_or_cookie_dialog(dom: &Dom, id: NodeId) -> bool {
    if is_explicit_modal_dialog(dom, id) {
        return true;
    }

    // Consent managers decorate page-level containers (`<body class="didomi-popup-open">`,
    // `<div id="app" class="has-consent">`): never treat landmarks or large text-bearing
    // wrappers as an overlay.
    if matches!(
        dom.tag(id),
        Some("html" | "body" | "main" | "article" | "head")
    ) {
        return false;
    }
    if dom.attr(id, "class").is_none() && dom.attr(id, "id").is_none() {
        return false;
    }

    let id_cls = format!(
        "{} {}",
        dom.attr(id, "id").unwrap_or(""),
        dom.attr(id, "class").unwrap_or("")
    )
    .to_ascii_lowercase();

    let matched = [
        "cookie-banner",
        "cookie-consent",
        "cookie-modal",
        "cookie-notice",
        "consent-banner",
        "consent-modal",
        "gdpr-banner",
        "onetrust",
        "cookiebot",
        "didomi",
        "cookiebanner",
        "cookie_banner",
        "cookieconsent",
        "cookie-wall",
        "cookiewall",
        "cc-window",
        "cc-banner",
        "qc-cmp",
        "sp_message",
        "truste",
        "trustarc",
        "usercentrics",
        "cmp-container",
        "privacy-banner",
        "consent",
        "login-modal",
        "auth-modal",
        "signin-modal",
        "signup-modal",
    ]
    .iter()
    .any(|token| id_cls.contains(token));
    if !matched {
        return false;
    }
    // Real consent / login overlays are short; a match on a page wrapper is a false positive.
    dom.text_content(id, None).split_whitespace().count() <= 400
}
