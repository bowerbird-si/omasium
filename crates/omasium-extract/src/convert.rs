//! Stage 3: Arena DOM → Typed `DocumentAst` conversion (`docs/reader.md` §2 Stage 3).
//!
//! Handles code blocks (language detection, gutter/copy-button stripping),
//! data vs. layout tables, KaTeX/MathJax TeX extraction, GFM admonitions,
//! figures + captions, task lists, definition lists, footnotes, and URL hygiene.

use crate::ast::{
    AlertKind, Block, DefinitionItem, ExtractOptions, FootnoteDefinition, Inline, ListItem,
    OmittedFrame, TableAlign,
};
use crate::dom::{Dom, NodeId, NodeKind};
use crate::metadata::{collapse_ws, strip_invisible_and_collapse};
use crate::prune::is_math_tex_script;
use crate::url_hygiene::{UrlOutcome, pick_best_image_src, sanitize_and_resolve_url};
use std::collections::HashMap;
use url::Url;

/// Mutable state threaded through Stage 3 AST construction.
pub struct ConvertCtx<'a> {
    pub dom: &'a Dom,
    pub pruned: &'a [bool],
    pub cross_origin_frames: &'a HashMap<NodeId, OmittedFrame>,
    pub base_url: Option<&'a Url>,
    pub options: &'a ExtractOptions,
    pub sanitized_urls: usize,
    pub stripped_nodes: usize,
    pub footnotes: Vec<FootnoteDefinition>,
    /// Whether cross-origin frames should emit visible `Block::OmittedFrameNotice` markers.
    pub emit_frame_notices: bool,
}

impl<'a> ConvertCtx<'a> {
    #[must_use]
    pub fn is_pruned(&self, id: NodeId) -> bool {
        self.pruned.get(id.0).copied().unwrap_or(false)
    }

    /// Converts all children of `container` into a normalized sequence of blocks.
    pub fn convert_children_to_blocks(&mut self, container: NodeId) -> Vec<Block> {
        let mut blocks = Vec::new();
        let mut pending_inlines = Vec::new();

        for &child in self.dom.children(container) {
            self.collect_node_into_blocks(child, &mut pending_inlines, &mut blocks);
        }
        flush_inlines_as_paragraph(&mut pending_inlines, &mut blocks);
        blocks
    }

    /// Converts a single DOM node into blocks.
    pub fn convert_node_to_blocks(&mut self, id: NodeId) -> Vec<Block> {
        let mut blocks = Vec::new();
        let mut pending_inlines = Vec::new();
        self.collect_node_into_blocks(id, &mut pending_inlines, &mut blocks);
        flush_inlines_as_paragraph(&mut pending_inlines, &mut blocks);
        blocks
    }

    fn collect_node_into_blocks(
        &mut self,
        id: NodeId,
        pending_inlines: &mut Vec<Inline>,
        blocks: &mut Vec<Block>,
    ) {
        if self.is_pruned(id) {
            return;
        }

        if let Some(frame) = self.cross_origin_frames.get(&id).cloned() {
            if self.emit_frame_notices {
                flush_inlines_as_paragraph(pending_inlines, blocks);
                blocks.push(Block::OmittedFrameNotice {
                    origin: frame.origin,
                    src: frame.src,
                });
            }
            return;
        }

        match &self.dom.nodes[id.0].kind {
            NodeKind::Text(t) => {
                push_collapsed_text(pending_inlines, t);
            }
            NodeKind::Element(elem) => {
                let tag = elem.tag.as_str();

                // Check for block-level math first (KaTeX display / MathJax display script / block <math>).
                if let Some(tex) = self.try_extract_block_math(id) {
                    flush_inlines_as_paragraph(pending_inlines, blocks);
                    blocks.push(Block::MathBlock { tex });
                    return;
                }

                // Substack footnote definition (`div.footnote > a.footnote-number + .footnote-content`).
                if crate::sites::is_substack_footnote(self.dom, id) {
                    flush_inlines_as_paragraph(pending_inlines, blocks);
                    self.collect_substack_footnote(id);
                    return;
                }

                // Check for footnote definitions section.
                if self.is_footnotes_section(id) {
                    flush_inlines_as_paragraph(pending_inlines, blocks);
                    self.collect_footnotes_section(id);
                    return;
                }

                // Check for GFM / Docusaurus / MDN / Sphinx / Rustdoc admonition callouts.
                if let Some(alert_kind) = self.detect_alert_kind(id) {
                    flush_inlines_as_paragraph(pending_inlines, blocks);
                    let inner_blocks = self.convert_alert_body(id);
                    if !inner_blocks.is_empty() {
                        blocks.push(Block::Alert {
                            kind: alert_kind,
                            blocks: inner_blocks,
                        });
                    }
                    return;
                }

                // Check for code-wrapper `<div>` containing a `<pre>` + Copy button chrome.
                if tag == "pre" || (tag == "div" && self.dom.has_class(id, "item-decl")) {
                    flush_inlines_as_paragraph(pending_inlines, blocks);
                    if let Some(cb) = self.convert_code_block(id) {
                        blocks.push(cb);
                    }
                    return;
                }

                // Strip standalone UI buttons ("Copy", "Copied", "Edit", theme toggles, etc.) outside prose.
                if tag == "button" && self.is_chrome_button(id) {
                    self.stripped_nodes += 1;
                    return;
                }

                // Substack / WordPress pull quotes (`<div class="pullquote"><p>…</p></div>`).
                if matches!(tag, "div" | "aside" | "section" | "figure")
                    && self.dom.attr(id, "class").is_some_and(|c| {
                        c.split_whitespace()
                            .any(|t| matches!(t, "pullquote" | "pull-quote" | "wp-block-pullquote"))
                    })
                {
                    flush_inlines_as_paragraph(pending_inlines, blocks);
                    let inner = self.convert_children_to_blocks(id);
                    if !inner.is_empty() {
                        blocks.push(Block::BlockQuote(inner));
                    }
                    return;
                }

                // Classic MediaWiki `<div class="thumb">` image figure container.
                if tag == "div" && self.dom.has_class(id, "thumb") {
                    flush_inlines_as_paragraph(pending_inlines, blocks);
                    if let Some(fig) = self.convert_wiki_thumb_figure(id) {
                        blocks.push(fig);
                        return;
                    }
                }

                match tag {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        let level = tag.as_bytes()[1] - b'0';
                        let heading_id = self
                            .dom
                            .id_attr(id)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .or_else(|| self.find_mw_headline_id(id));
                        let content = self.convert_heading_inlines(id);
                        if !inlines_are_empty(&content) {
                            blocks.push(Block::Heading {
                                level,
                                id: heading_id,
                                content,
                            });
                        }
                    }
                    "p" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        // If a `<p>` wraps only a display math or figure block, preserve cleanly.
                        let inlines = self.convert_children_to_inlines(id);
                        if !inlines_are_empty(&inlines) {
                            blocks.push(Block::Paragraph(inlines));
                        }
                    }
                    "blockquote" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        let inner = self.convert_children_to_blocks(id);
                        if !inner.is_empty() {
                            blocks.push(Block::BlockQuote(inner));
                        }
                    }
                    "ul" | "ol" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        let list = self.convert_list(id, tag == "ol");
                        if let Block::List { items, .. } = &list
                            && !items.is_empty()
                        {
                            blocks.push(list);
                        }
                    }
                    "table" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        if self.is_infobox_table(id) {
                            if let Some(tbl) = self.convert_infobox_table(id) {
                                blocks.push(tbl);
                            }
                        } else if self.is_layout_table(id) {
                            let unwrapped = self.unwrap_layout_table(id);
                            blocks.extend(unwrapped);
                        } else if let Some(table_block) = self.convert_data_table(id) {
                            blocks.push(table_block);
                        }
                    }
                    "figure" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        if let Some(fig) = self.convert_figure(id) {
                            blocks.push(fig);
                        } else if !self.subtree_has_tag(id, &["img", "picture"]) {
                            // Non-image `<figure>` (e.g. code or table figure): convert normally.
                            // For image figures whose `<img>` was a tracking pixel / blocked / icon,
                            // never promote `<figcaption>` into a stray body paragraph.
                            let fallback = self.convert_children_to_blocks(id);
                            blocks.extend(fallback);
                        }
                    }
                    "figcaption" => {
                        // Never promote a stray `<figcaption>` into a duplicate body paragraph
                        // outside `convert_figure`.
                        self.stripped_nodes += 1;
                    }
                    "dl" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        // MediaWiki indented display equations (`: <math>...</math>`) render as
                        // `<dl><dd><span class="mwe-math-element">...</span></dd></dl>`.
                        if let Some(tex) = self.try_extract_dl_display_math(id) {
                            blocks.push(Block::MathBlock { tex });
                        } else {
                            let dl = self.convert_definition_list(id);
                            if !dl.is_empty() {
                                blocks.push(Block::DefinitionList(dl));
                            }
                        }
                    }
                    "hr" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        blocks.push(Block::ThematicBreak);
                    }
                    "div" | "section" | "article" | "main" | "header" | "footer" | "aside"
                    | "nav" | "details" | "summary" | "address" | "fieldset" | "form" | "body"
                    | "html" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        let mut sub_inlines = Vec::new();
                        for &child in self.dom.children(id) {
                            self.collect_node_into_blocks(child, &mut sub_inlines, blocks);
                        }
                        flush_inlines_as_paragraph(&mut sub_inlines, blocks);
                    }
                    // Inline element at block boundary: accumulate into pending paragraph.
                    _ => {
                        self.collect_node_into_inlines(id, pending_inlines);
                    }
                }
            }
            NodeKind::Document => {
                for &child in self.dom.children(id) {
                    self.collect_node_into_blocks(child, pending_inlines, blocks);
                }
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------
    // Inline conversion
    // -----------------------------------------------------------------------

    pub fn convert_children_to_inlines(&mut self, container: NodeId) -> Vec<Inline> {
        let mut out = Vec::new();
        for &child in self.dom.children(container) {
            self.collect_node_into_inlines(child, &mut out);
        }
        normalize_inlines(out)
    }

    fn find_mw_headline_id(&self, heading: NodeId) -> Option<String> {
        for &child in self.dom.children(heading) {
            if self.is_pruned(child) {
                continue;
            }
            if self.dom.has_class(child, "mw-headline")
                && let Some(id_attr) = self.dom.id_attr(child)
            {
                let trimmed = id_attr.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
        None
    }

    fn convert_heading_inlines(&mut self, heading: NodeId) -> Vec<Inline> {
        let mut out = Vec::new();
        for &child in self.dom.children(heading) {
            if self.is_heading_permalink_chrome(child) || self.is_heading_edit_chrome(child) {
                self.stripped_nodes += 1;
                continue;
            }
            self.collect_node_into_inlines(child, &mut out);
        }
        normalize_inlines(out)
    }

    fn is_heading_edit_chrome(&self, id: NodeId) -> bool {
        self.dom.has_class(id, "mw-editsection") || self.dom.has_class(id, "mw-editsection-bracket")
    }

    fn is_heading_permalink_chrome(&self, id: NodeId) -> bool {
        if self.dom.tag(id) != Some("a") {
            return false;
        }
        if let Some(cls) = self.dom.attr(id, "class") {
            let lower = cls.to_ascii_lowercase();
            if lower.contains("anchor")
                || lower.contains("headerlink")
                || lower.contains("hash-link")
                || lower.contains("permalink")
            {
                let text = self.dom.text_content(id, Some(self.pruned));
                let trimmed = text.trim();
                if trimmed.is_empty() || matches!(trimmed, "#" | "§" | "¶" | "🔗" | "Link") {
                    return true;
                }
            }
        }
        let text = self.dom.text_content(id, Some(self.pruned));
        matches!(text.trim(), "#" | "§" | "¶")
    }

    fn collect_node_into_inlines(&mut self, id: NodeId, out: &mut Vec<Inline>) {
        if self.is_pruned(id) || self.cross_origin_frames.contains_key(&id) {
            return;
        }

        match &self.dom.nodes[id.0].kind {
            NodeKind::Text(t) => push_collapsed_text(out, t),
            NodeKind::Element(elem) => {
                let tag = elem.tag.as_str();

                // Inline KaTeX / MathJax / `<math>` TeX extraction.
                if let Some(tex) = self.try_extract_inline_math(id) {
                    out.push(Inline::MathInline(tex));
                    return;
                }

                if tag == "button" && self.is_chrome_button(id) {
                    self.stripped_nodes += 1;
                    return;
                }

                if (tag == "sup" || tag == "span") && self.is_inline_wiki_maintenance_noise(id) {
                    self.stripped_nodes += 1;
                    return;
                }

                match tag {
                    "br" => out.push(Inline::HardBreak),
                    "code" | "kbd" | "samp" | "tt" => {
                        let raw = self.dom.text_content(id, Some(self.pruned));
                        let clean = collapse_ws(&raw);
                        if !clean.is_empty() {
                            out.push(Inline::Code(clean));
                        }
                    }
                    "em" | "i" | "cite" | "var" => {
                        let inner = self.convert_children_to_inlines(id);
                        if !inlines_are_empty(&inner) {
                            out.push(Inline::Emphasis(inner));
                        }
                    }
                    "strong" | "b" => {
                        let inner = self.convert_children_to_inlines(id);
                        if !inlines_are_empty(&inner) {
                            out.push(Inline::Strong(inner));
                        }
                    }
                    "del" | "s" | "strike" => {
                        let inner = self.convert_children_to_inlines(id);
                        if !inlines_are_empty(&inner) {
                            out.push(Inline::Strikethrough(inner));
                        }
                    }
                    "sup" => {
                        if let Some(fn_id) = self.try_extract_footnote_ref(id) {
                            out.push(Inline::FootnoteRef(fn_id));
                        } else {
                            for &child in self.dom.children(id) {
                                self.collect_node_into_inlines(child, out);
                            }
                        }
                    }
                    "a" => {
                        if let Some(fn_id) = self.try_extract_footnote_ref_anchor(id) {
                            out.push(Inline::FootnoteRef(fn_id));
                            return;
                        }
                        let inner = self.convert_children_to_inlines(id);
                        if inlines_are_empty(&inner) {
                            return;
                        }
                        let raw_href = self.dom.attr(id, "href").unwrap_or("");
                        match sanitize_and_resolve_url(
                            raw_href,
                            self.base_url,
                            self.options.strip_tracking_params,
                        ) {
                            UrlOutcome::Safe(href) => {
                                let title = self
                                    .dom
                                    .attr(id, "title")
                                    .map(collapse_ws)
                                    .filter(|s| !s.is_empty());
                                out.push(Inline::Link {
                                    href,
                                    title,
                                    content: inner,
                                });
                            }
                            UrlOutcome::BlockedScheme => {
                                self.sanitized_urls += 1;
                                // Keep visible anchor text, drop dangerous href completely.
                                out.extend(inner);
                            }
                            UrlOutcome::Empty => {
                                out.extend(inner);
                            }
                        }
                    }
                    "img" => {
                        if let Some(img) = self.convert_img(id) {
                            out.push(img);
                        }
                    }
                    "input" => {
                        // Handled inside list items for task checkboxes; ignore raw inputs elsewhere.
                    }
                    _ if is_block_level_tag(tag) => {
                        // Block-level element flattened into an inline context (card links
                        // wrapping `<div>Dossier</div><span>Natuurbranden</span>`): keep a
                        // word boundary so labels never glue together.
                        push_collapsed_text(out, " ");
                        for &child in self.dom.children(id) {
                            self.collect_node_into_inlines(child, out);
                        }
                        push_collapsed_text(out, " ");
                    }
                    _ => {
                        for &child in self.dom.children(id) {
                            self.collect_node_into_inlines(child, out);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn convert_img(&mut self, id: NodeId) -> Option<Inline> {
        let src = self.dom.attr(id, "src");
        let picture_srcset = self.find_picture_source_srcset(id);
        let srcset = self
            .dom
            .attr(id, "srcset")
            .or_else(|| self.dom.attr(id, "data-srcset"))
            .or(picture_srcset.as_deref());
        let data_src = self
            .dom
            .attr(id, "data-src")
            .or_else(|| self.dom.attr(id, "data-original"))
            .or_else(|| self.dom.attr(id, "data-lazy-src"));
        let alt = self
            .dom
            .attr(id, "alt")
            .map(collapse_ws)
            .unwrap_or_default();
        let title = self
            .dom
            .attr(id, "title")
            .map(collapse_ws)
            .filter(|s| !s.is_empty());

        let mut outcome = pick_best_image_src(
            src,
            srcset,
            data_src,
            self.base_url,
            self.options.strip_tracking_params,
        );
        // JS-hydrated lazy images keep a `data:image/svg+xml` placeholder (or a tiny
        // `/freeze/` blur-up preview) in `src` and the real image inside a sibling
        // `<noscript><img …></noscript>` fallback.
        if !matches!(outcome, UrlOutcome::Safe(_)) {
            if let Some(fallback) = self.find_noscript_img_fallback(id) {
                outcome = fallback;
            }
        } else if self.is_blur_placeholder_img(id)
            && let Some(fallback @ UrlOutcome::Safe(_)) = self.find_noscript_img_fallback(id)
        {
            outcome = fallback;
        }

        match outcome {
            UrlOutcome::Safe(resolved) => {
                if self.is_decorative_or_tracking_img(id, &resolved, &alt) {
                    self.stripped_nodes += 1;
                    return None;
                }
                Some(Inline::Image {
                    src: resolved,
                    alt,
                    title,
                })
            }
            UrlOutcome::BlockedScheme => {
                self.sanitized_urls += 1;
                self.stripped_nodes += 1;
                None
            }
            UrlOutcome::Empty => None,
        }
    }

    fn has_ancestor_tag(&self, id: NodeId, tags: &[&str], max_hops: usize) -> bool {
        let mut cur = self.dom.parent(id);
        let mut hops = 0usize;
        while let Some(p) = cur {
            if hops >= max_hops {
                break;
            }
            if self.dom.tag(p).is_some_and(|t| tags.contains(&t)) {
                return true;
            }
            hops += 1;
            cur = self.dom.parent(p);
        }
        false
    }

    /// Finds a `<noscript><img src="…"></noscript>` fallback next to a lazy `<img>`
    /// (siblings of the image or of its wrapper).
    fn find_noscript_img_fallback(&self, img_id: NodeId) -> Option<UrlOutcome> {
        let mut scope = self.dom.parent(img_id);
        for _ in 0..2 {
            let parent = scope?;
            for &sib in self.dom.children(parent) {
                if self.dom.tag(sib) == Some("noscript")
                    && let Some(outcome) = self.noscript_img_outcome(sib)
                {
                    return Some(outcome);
                }
            }
            scope = self.dom.parent(parent);
        }
        None
    }

    /// Parses the first `<img>` inside a `<noscript>` (html5ever keeps its content as raw
    /// text because scripting is enabled) and resolves its best source.
    fn noscript_img_outcome(&self, noscript: NodeId) -> Option<UrlOutcome> {
        let raw = self.dom.text_content(noscript, None);
        let attrs = parse_raw_img_attrs(&raw)?;
        let get = |name: &str| {
            attrs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        let outcome = pick_best_image_src(
            get("src"),
            get("srcset"),
            get("data-src"),
            self.base_url,
            self.options.strip_tracking_params,
        );
        matches!(outcome, UrlOutcome::Safe(_)).then_some(outcome)
    }

    fn find_picture_source_srcset(&self, img_id: NodeId) -> Option<String> {
        let parent = self.dom.parent(img_id)?;
        if self.dom.tag(parent) != Some("picture") {
            return None;
        }
        let mut best: Option<String> = None;
        for &sibling in self.dom.children(parent) {
            if self.is_pruned(sibling) || self.dom.tag(sibling) != Some("source") {
                continue;
            }
            if let Some(ss) = self
                .dom
                .attr(sibling, "srcset")
                .or_else(|| self.dom.attr(sibling, "data-srcset"))
            {
                let trimmed = ss.trim();
                if !trimmed.is_empty() {
                    let ty = self.dom.attr(sibling, "type").unwrap_or("");
                    if best.is_none()
                        || ty.contains("png")
                        || ty.contains("jpeg")
                        || ty.contains("webp")
                    {
                        best = Some(trimmed.to_owned());
                    }
                }
            }
        }
        best
    }

    fn is_decorative_or_tracking_img(&self, id: NodeId, resolved_src: &str, alt: &str) -> bool {
        if let Some(role) = self.dom.attr(id, "role")
            && (role.eq_ignore_ascii_case("presentation") || role.eq_ignore_ascii_case("none"))
            && !self.has_ancestor_tag(id, &["figure", "picture"], 4)
        {
            // Medium marks every content `<figure><picture><img role="presentation">` as
            // presentational; only bare decorative images are dropped.
            return true;
        }

        let lower_src = resolved_src.to_ascii_lowercase();
        for tracker in [
            "spacer.gif",
            "blank.gif",
            "pixel.gif",
            "pixel.png",
            "transparent.gif",
            "1x1.gif",
            "1x1.png",
            "/1x1.",
            "/pixel?",
            "/beacon",
            "doubleclick.net",
            "googlesyndication.com",
            "facebook.com/tr",
            "bat.bing.com",
        ] {
            if lower_src.contains(tracker) {
                return true;
            }
        }

        let width_px = self.parse_img_dimension_px(id, "width");
        let height_px = self.parse_img_dimension_px(id, "height");
        if width_px.is_some_and(|w| w <= 2.0) || height_px.is_some_and(|h| h <= 2.0) {
            return true;
        }

        let mut has_icon_or_avatar_class = false;
        if let Some(cls) = self.dom.attr(id, "class") {
            for raw_tok in cls.split_whitespace() {
                let tok = raw_tok.to_ascii_lowercase();
                if matches!(
                    tok.as_str(),
                    "icon"
                        | "avatar"
                        | "user-avatar"
                        | "author-avatar"
                        | "profile-avatar"
                        | "profile-pic"
                        | "favicon"
                        | "emoji"
                        | "ui-icon"
                        | "mw-ui-icon"
                        | "badge-icon"
                        | "social-icon"
                        | "brand-icon"
                        | "nav-icon"
                        | "sprite"
                        | "noviewer"
                ) {
                    has_icon_or_avatar_class = true;
                    break;
                }
            }
        }
        if has_icon_or_avatar_class {
            let is_large =
                width_px.is_some_and(|w| w >= 120.0) || height_px.is_some_and(|h| h >= 120.0);
            if !is_large {
                return true;
            }
        }

        if let (Some(w), Some(h)) = (width_px, height_px)
            && w <= 32.0
            && h <= 32.0
            && (alt.is_empty()
                || lower_src.contains("icon")
                || lower_src.contains("avatar")
                || lower_src.contains("favicon")
                || lower_src.contains("emoji")
                || lower_src.contains("badge"))
        {
            return true;
        }

        false
    }

    fn parse_img_dimension_px(&self, id: NodeId, prop: &str) -> Option<f64> {
        if let Some(raw) = self.dom.attr(id, prop) {
            let trimmed = raw.trim().trim_end_matches("px").trim();
            if let Ok(v) = trimmed.parse::<f64>()
                && v >= 0.0
            {
                return Some(v);
            }
        }
        if let Some(style) = self.dom.attr(id, "style") {
            for decl in style.split(';') {
                if let Some((k, v)) = decl.split_once(':')
                    && k.trim().eq_ignore_ascii_case(prop)
                {
                    let val = v
                        .split("!important")
                        .next()
                        .unwrap_or(v)
                        .trim()
                        .to_ascii_lowercase();
                    if let Some(num) = val
                        .strip_suffix("px")
                        .or_else(|| (val == "0").then_some("0"))
                        && let Ok(parsed) = num.trim().parse::<f64>()
                        && parsed >= 0.0
                    {
                        return Some(parsed);
                    }
                }
            }
        }
        None
    }

    fn is_inline_wiki_maintenance_noise(&self, id: NodeId) -> bool {
        if self.dom.has_class(id, "mw-editsection")
            || self.dom.has_class(id, "Inline-Template")
            || self.dom.has_class(id, "Template-Fact")
        {
            return true;
        }
        let text = collapse_ws(&self.dom.text_content(id, Some(self.pruned))).to_ascii_lowercase();
        matches!(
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
        )
    }

    // -----------------------------------------------------------------------
    // Code blocks
    // -----------------------------------------------------------------------

    fn convert_code_block(&self, id: NodeId) -> Option<Block> {
        let language = self.detect_code_language(id);
        let mut buf = String::new();
        self.collect_code_text(id, &mut buf);

        // Normalize CRLF -> LF and strip leading/trailing single boundary newlines while preserving indentation.
        let normalized = buf.replace("\r\n", "\n");
        let trimmed = normalized
            .strip_prefix('\n')
            .unwrap_or(&normalized)
            .trim_end_matches('\n')
            .to_owned();

        if trimmed.trim().is_empty() {
            return None;
        }
        Some(Block::CodeBlock {
            language,
            code: trimmed,
        })
    }

    fn detect_code_language(&self, pre_id: NodeId) -> Option<String> {
        if self.dom.has_class(pre_id, "item-decl") {
            return Some("rust".to_owned());
        }
        // Check `<pre>` itself, its inner `<code>` child, and its immediate parent wrapper.
        let mut candidates = vec![pre_id];
        for &child in self.dom.children(pre_id) {
            if self.dom.tag(child) == Some("code") {
                candidates.push(child);
            }
        }
        if let Some(parent) = self.dom.parent(pre_id) {
            candidates.push(parent);
        }

        for nid in candidates {
            for attr_name in ["data-lang", "data-language", "lang"] {
                if let Some(v) = self.dom.attr(nid, attr_name)
                    && let Some(lang) = normalize_code_lang(v)
                {
                    return Some(lang);
                }
            }
            if let Some(cls) = self.dom.attr(nid, "class") {
                for tok in cls.split_whitespace() {
                    for prefix in [
                        "language-",
                        "lang-",
                        "highlight-source-",
                        "brush:",
                        "sourceCode-",
                    ] {
                        if let Some(rest) = tok.strip_prefix(prefix)
                            && let Some(lang) = normalize_code_lang(rest)
                        {
                            return Some(lang);
                        }
                    }
                }
                // Rustdoc `<pre class="rust ...">`
                for tok in cls.split_whitespace() {
                    if matches!(
                        tok,
                        "rust"
                            | "python"
                            | "javascript"
                            | "typescript"
                            | "bash"
                            | "sh"
                            | "json"
                            | "yaml"
                            | "toml"
                            | "html"
                            | "css"
                            | "sql"
                            | "c"
                            | "cpp"
                            | "go"
                            | "lua"
                            | "diff"
                    ) {
                        return Some(tok.to_owned());
                    }
                }
            }
        }
        None
    }

    fn collect_code_text(&self, id: NodeId, out: &mut String) {
        if self.is_pruned(id) {
            return;
        }
        match &self.dom.nodes[id.0].kind {
            NodeKind::Text(t) => out.push_str(t),
            NodeKind::Element(elem) => {
                let tag = elem.tag.as_str();
                // Strip copy buttons and line-number gutters inside `<pre>`.
                if tag == "button" {
                    return;
                }
                if self.is_code_gutter(id) {
                    return;
                }
                if tag == "br" {
                    out.push('\n');
                    return;
                }
                // Syntax highlighters / Medium / Substack wrap each code line in a block
                // `<div>` / `<p>` or a `<span class="line">` without literal newlines.
                let is_line_wrapper = matches!(tag, "div" | "p" | "li" | "tr")
                    || (tag == "span" && self.is_code_line_span(id));
                if is_line_wrapper && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                for &child in self.dom.children(id) {
                    self.collect_code_text(child, out);
                }
                if is_line_wrapper && tag != "span" && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            _ => {}
        }
    }

    fn is_code_line_span(&self, id: NodeId) -> bool {
        self.dom.attr(id, "class").is_some_and(|cls| {
            cls.split_whitespace().any(|t| {
                matches!(
                    t,
                    "line"
                        | "code-line"
                        | "token-line"
                        | "highlight-line"
                        | "cm-line"
                        | "ql-code-block"
                )
            })
        })
    }

    fn is_code_gutter(&self, id: NodeId) -> bool {
        if let Some(cls) = self.dom.attr(id, "class") {
            for tok in cls.split_whitespace() {
                if matches!(
                    tok,
                    "line-numbers-rows"
                        | "line-number"
                        | "lineno"
                        | "hljs-ln-numbers"
                        | "blob-num"
                        | "copy-button"
                        | "copy-code"
                        | "tooltip"
                ) {
                    return true;
                }
            }
        }
        if let Some(style) = self.dom.attr(id, "style") {
            let lower = style.to_ascii_lowercase();
            if lower.contains("user-select: none") || lower.contains("user-select:none") {
                let text = self.dom.text_content(id, Some(self.pruned));
                let trimmed = text.trim();
                if trimmed
                    .chars()
                    .all(|c| c.is_ascii_digit() || c.is_whitespace())
                {
                    return true;
                }
            }
        }
        false
    }

    fn is_chrome_button(&self, id: NodeId) -> bool {
        if let Some(cls) = self.dom.attr(id, "class") {
            let lower = cls.to_ascii_lowercase();
            for marker in [
                "copy",
                "share",
                "reaction",
                "toggle",
                "theme",
                "menu",
                "close",
                "dismiss",
                "icon-btn",
                "icon-button",
                "action-btn",
                "bookmark",
                "favorite",
                "follow",
                "auth",
                "login",
                "signin",
                "signup",
            ] {
                if lower.contains(marker) {
                    return true;
                }
            }
        }
        let text = collapse_ws(&self.dom.text_content(id, Some(self.pruned))).to_ascii_lowercase();
        if text.is_empty()
            || text.chars().all(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '×' | '✕'
                            | '✖'
                            | '☰'
                            | '⋯'
                            | '⋮'
                            | '+'
                            | '-'
                            | '‹'
                            | '›'
                            | '«'
                            | '»'
                            | '↑'
                            | '↓'
                            | '★'
                            | '☆'
                            | '♡'
                            | '♥'
                    )
            })
        {
            return true;
        }
        matches!(
            text.as_str(),
            "copy"
                | "copied"
                | "copy code"
                | "copy link"
                | "edit"
                | "run"
                | "share"
                | "subscribe"
                | "sign in"
                | "log in"
                | "login"
                | "sign up"
                | "signup"
                | "register"
                | "close"
                | "dismiss"
                | "cancel"
                | "accept"
                | "accept all"
                | "reject"
                | "reject all"
                | "menu"
                | "open menu"
                | "close menu"
                | "search"
                | "filter"
                | "filters"
                | "sort"
                | "reset"
                | "clear"
                | "toggle theme"
                | "dark mode"
                | "light mode"
                | "save"
                | "saved"
                | "bookmark"
                | "compare"
                | "follow"
                | "following"
                | "load more"
                | "show more"
                | "see more"
                | "back to top"
                | "skip to content"
        )
    }

    // -----------------------------------------------------------------------
    // Math (KaTeX, MathJax & MediaWiki `.mwe-math-element`)
    // -----------------------------------------------------------------------

    fn try_extract_block_math(&self, id: NodeId) -> Option<String> {
        let tag = self.dom.tag(id)?;
        if tag == "script"
            && is_math_tex_script(self.dom, id)
            && self
                .dom
                .attr(id, "type")
                .is_some_and(|t| t.to_ascii_lowercase().contains("mode=display"))
        {
            let tex = clean_extracted_tex(&self.dom.text_content(id, None));
            return (!tex.is_empty()).then_some(tex);
        }
        if self.dom.has_class(id, "katex-display")
            || (tag == "math"
                && self
                    .dom
                    .attr(id, "display")
                    .is_some_and(|d| d.eq_ignore_ascii_case("block")))
            || (self.dom.has_class(id, "math-display") && self.dom.has_attr(id, "data-latex"))
            || (self.dom.has_class(id, "mwe-math-element") && self.is_display_mwe_math(id))
        {
            return self.find_tex_annotation(id);
        }
        None
    }

    fn try_extract_dl_display_math(&self, dl_id: NodeId) -> Option<String> {
        let mut math_node = None;
        for &child in self.dom.children(dl_id) {
            if self.is_pruned(child) {
                continue;
            }
            if self.dom.tag(child) == Some("dt") {
                return None;
            }
            if self.dom.tag(child) == Some("dd") {
                for &grand in self.dom.children(child) {
                    if self.is_pruned(grand) {
                        continue;
                    }
                    match &self.dom.nodes[grand.0].kind {
                        NodeKind::Text(t) if t.trim().is_empty() => {}
                        NodeKind::Element(_)
                            if self.dom.has_class(grand, "mwe-math-element")
                                || self.dom.tag(grand) == Some("math") =>
                        {
                            if math_node.is_some() {
                                return None;
                            }
                            math_node = Some(grand);
                        }
                        _ => return None,
                    }
                }
            }
        }
        self.find_tex_annotation(math_node?)
    }

    fn is_display_mwe_math(&self, root: NodeId) -> bool {
        let mut stack = vec![root];
        while let Some(nid) = stack.pop() {
            if self.dom.has_class(nid, "mwe-math-mathml-display")
                || self.dom.has_class(nid, "mwe-math-fallback-image-display")
                || (self.dom.tag(nid) == Some("math")
                    && self
                        .dom
                        .attr(nid, "display")
                        .is_some_and(|d| d.eq_ignore_ascii_case("block")))
            {
                return true;
            }
            for &child in self.dom.children(nid) {
                stack.push(child);
            }
        }
        false
    }

    fn try_extract_inline_math(&self, id: NodeId) -> Option<String> {
        let tag = self.dom.tag(id)?;
        if tag == "script" && is_math_tex_script(self.dom, id) {
            let tex = clean_extracted_tex(&self.dom.text_content(id, None));
            return (!tex.is_empty()).then_some(tex);
        }
        if self.dom.has_class(id, "katex")
            || self.dom.has_class(id, "mwe-math-element")
            || tag == "math"
            || self.dom.has_attr(id, "data-latex")
        {
            return self.find_tex_annotation(id);
        }
        None
    }

    fn find_tex_annotation(&self, root: NodeId) -> Option<String> {
        if let Some(latex) = self.dom.attr(root, "data-latex") {
            let t = clean_extracted_tex(latex);
            if !t.is_empty() {
                return Some(t);
            }
        }
        // Depth-first search for `<annotation encoding="application/x-tex">` or `<math alttext="...">`.
        let mut stack = vec![root];
        let mut alttext_fallback: Option<String> = None;
        while let Some(nid) = stack.pop() {
            if self.is_pruned(nid) {
                continue;
            }
            if let Some(tag) = self.dom.tag(nid) {
                if tag == "annotation"
                    && self.dom.attr(nid, "encoding").is_some_and(|enc| {
                        let lower = enc.to_ascii_lowercase();
                        lower.contains("x-tex") || lower.contains("latex")
                    })
                {
                    let tex = clean_extracted_tex(&self.dom.text_content(nid, None));
                    if !tex.is_empty() {
                        return Some(tex);
                    }
                }
                if tag == "math"
                    && alttext_fallback.is_none()
                    && let Some(alt) = self.dom.attr(nid, "alttext")
                {
                    let trimmed = clean_extracted_tex(alt);
                    if !trimmed.is_empty() {
                        alttext_fallback = Some(trimmed);
                    }
                }
                if tag == "img"
                    && alttext_fallback.is_none()
                    && (self.dom.has_class(nid, "mwe-math-fallback-image-inline")
                        || self.dom.has_class(nid, "mwe-math-fallback-image-display"))
                    && let Some(alt) = self.dom.attr(nid, "alt")
                {
                    let trimmed = clean_extracted_tex(alt);
                    if !trimmed.is_empty() {
                        alttext_fallback = Some(trimmed);
                    }
                }
            }
            for &child in self.dom.children(nid).iter().rev() {
                stack.push(child);
            }
        }
        alttext_fallback
    }

    // -----------------------------------------------------------------------
    // Admonitions / GFM Alerts
    // -----------------------------------------------------------------------

    fn detect_alert_kind(&self, id: NodeId) -> Option<AlertKind> {
        let tag = self.dom.tag(id)?;
        if !matches!(tag, "div" | "blockquote" | "aside" | "section") {
            return None;
        }
        let cls = self.dom.attr(id, "class")?.to_ascii_lowercase();
        let tokens: Vec<&str> = cls.split_whitespace().collect();

        // GitHub markdown alerts
        if tokens.contains(&"markdown-alert-note") {
            return Some(AlertKind::Note);
        }
        if tokens.contains(&"markdown-alert-tip") {
            return Some(AlertKind::Tip);
        }
        if tokens.contains(&"markdown-alert-important") {
            return Some(AlertKind::Important);
        }
        if tokens.contains(&"markdown-alert-warning") {
            return Some(AlertKind::Warning);
        }
        if tokens.contains(&"markdown-alert-caution") {
            return Some(AlertKind::Caution);
        }

        // Docusaurus / Sphinx / MDN / Rustdoc callouts
        let is_callout = tokens.iter().any(|t| {
            matches!(
                *t,
                "admonition" | "callout" | "notecard" | "markdown-alert" | "theme-admonition"
            ) || t.starts_with("admonition-")
                || t.starts_with("callout-")
        });
        if !is_callout {
            return None;
        }

        if tokens.iter().any(|t| {
            matches!(
                *t,
                "admonition-caution"
                    | "admonition-danger"
                    | "callout-danger"
                    | "danger"
                    | "caution"
                    | "deprecated"
            )
        }) {
            return Some(AlertKind::Caution);
        }
        if tokens
            .iter()
            .any(|t| matches!(*t, "admonition-warning" | "callout-warning" | "warning"))
        {
            return Some(AlertKind::Warning);
        }
        if tokens.iter().any(|t| {
            matches!(
                *t,
                "admonition-important" | "callout-important" | "important"
            )
        }) {
            return Some(AlertKind::Important);
        }
        if tokens
            .iter()
            .any(|t| matches!(*t, "admonition-tip" | "callout-tip" | "tip"))
        {
            return Some(AlertKind::Tip);
        }
        Some(AlertKind::Note)
    }

    fn convert_alert_body(&mut self, id: NodeId) -> Vec<Block> {
        let mut blocks = Vec::new();
        let mut pending = Vec::new();
        for &child in self.dom.children(id) {
            if self.is_alert_title_chrome(child) {
                continue;
            }
            self.collect_node_into_blocks(child, &mut pending, &mut blocks);
        }
        flush_inlines_as_paragraph(&mut pending, &mut blocks);
        blocks
    }

    fn is_alert_title_chrome(&self, id: NodeId) -> bool {
        if let Some(cls) = self.dom.attr(id, "class") {
            let lower = cls.to_ascii_lowercase();
            if lower.contains("markdown-alert-title")
                || lower.contains("admonition-title")
                || lower.contains("admonition-heading")
                || lower.contains("callout-title")
            {
                let text =
                    collapse_ws(&self.dom.text_content(id, Some(self.pruned))).to_ascii_lowercase();
                if matches!(
                    text.as_str(),
                    "note" | "tip" | "important" | "warning" | "caution" | "danger" | "info"
                ) {
                    return true;
                }
            }
        }
        false
    }

    // -----------------------------------------------------------------------
    // Lists & Task Lists
    // -----------------------------------------------------------------------

    fn convert_list(&mut self, list_id: NodeId, ordered: bool) -> Block {
        let start = if ordered {
            self.dom
                .attr(list_id, "start")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(1)
        } else {
            1
        };

        let mut items = Vec::new();
        for &child in self.dom.children(list_id) {
            if self.is_pruned(child) || self.dom.tag(child) != Some("li") {
                continue;
            }
            let checked = self.detect_task_checkbox(child);
            let blocks = self.convert_children_to_blocks(child);
            if !blocks.is_empty() || checked.is_some() {
                items.push(ListItem { checked, blocks });
            }
        }

        Block::List {
            ordered,
            start,
            items,
        }
    }

    fn detect_task_checkbox(&self, li_id: NodeId) -> Option<bool> {
        for &child in self.dom.children(li_id) {
            if self.is_pruned(child) {
                continue;
            }
            if let Some(res) = self.check_checkbox_node(child) {
                return Some(res);
            }
            // Sometimes `<p><input type="checkbox"> ...</p>`
            if self.dom.tag(child) == Some("p") {
                for &grand in self.dom.children(child) {
                    if let Some(res) = self.check_checkbox_node(grand) {
                        return Some(res);
                    }
                }
            }
        }
        None
    }

    fn check_checkbox_node(&self, id: NodeId) -> Option<bool> {
        if self.dom.tag(id) == Some("input")
            && self
                .dom
                .attr(id, "type")
                .is_some_and(|t| t.eq_ignore_ascii_case("checkbox"))
        {
            return Some(self.dom.has_attr(id, "checked"));
        }
        None
    }

    // -----------------------------------------------------------------------
    // Tables (Data vs. Layout)
    // -----------------------------------------------------------------------

    pub(crate) fn is_infobox_table(&self, table_id: NodeId) -> bool {
        self.dom.has_class(table_id, "infobox")
            || self.dom.has_class(table_id, "infobox_v2")
            || self.dom.has_class(table_id, "infobox_v3")
    }

    /// Converts a Wikipedia/MediaWiki `.infobox` table (when preserved in `Full` mode)
    /// into a clean, compact 2-column key-fact table instead of 40 layout fragments.
    fn convert_infobox_table(&mut self, table_id: NodeId) -> Option<Block> {
        let mut title_header: Option<Vec<Inline>> = self
            .dom
            .children(table_id)
            .iter()
            .copied()
            .find(|&c| !self.is_pruned(c) && self.dom.tag(c) == Some("caption"))
            .map(|cap| self.convert_children_to_inlines(cap))
            .filter(|inls| !inlines_are_empty(inls));

        let rows = self.collect_direct_table_rows(table_id);
        let mut fact_rows: Vec<Vec<Vec<Inline>>> = Vec::new();

        for row_id in rows {
            let cells = self.collect_row_cells(row_id);
            if cells.len() == 1 && title_header.is_none() && self.dom.tag(cells[0]) == Some("th") {
                let inlines = self.convert_children_to_inlines(cells[0]);
                if !inlines_are_empty(&inlines) {
                    title_header = Some(inlines);
                }
            } else if cells.len() >= 2
                && (self.dom.tag(cells[0]) == Some("th")
                    || self.dom.has_class(cells[0], "infobox-label"))
            {
                let key = self.convert_children_to_inlines(cells[0]);
                let val = self.convert_children_to_inlines(cells[1]);
                if !inlines_are_empty(&key) && !inlines_are_empty(&val) {
                    fact_rows.push(vec![key, val]);
                }
            }
        }

        if fact_rows.is_empty() {
            return self.convert_data_table(table_id);
        }

        let col0 = title_header.unwrap_or_else(|| vec![Inline::Text("Field".to_owned())]);
        let col1 = vec![Inline::Text("Value".to_owned())];
        Some(Block::Table {
            headers: vec![col0, col1],
            alignments: vec![TableAlign::Left, TableAlign::Left],
            rows: fact_rows,
        })
    }

    pub(crate) fn is_layout_table(&self, table_id: NodeId) -> bool {
        if self.dom.has_class(table_id, "wikitable") {
            return false;
        }
        if let Some(role) = self.dom.attr(table_id, "role")
            && (role.eq_ignore_ascii_case("presentation") || role.eq_ignore_ascii_case("none"))
        {
            return true;
        }
        if self.dom.has_class(table_id, "layout") || self.dom.has_class(table_id, "itemlist") {
            return true;
        }

        let rows = self.collect_direct_table_rows(table_id);
        if rows.is_empty() {
            return true;
        }

        let mut has_th = false;
        let mut max_cols = 0usize;
        for &row in &rows {
            let cells = self.collect_row_cells(row);
            max_cols = max_cols.max(cells.len());
            for &cell in &cells {
                if self.dom.tag(cell) == Some("th") {
                    has_th = true;
                }
                // Any nested table or major sectioning landmark inside a cell signals a layout table.
                if self.subtree_has_tag(
                    cell,
                    &[
                        "table", "article", "section", "nav", "main", "header", "footer",
                    ],
                ) {
                    return true;
                }
            }
        }

        if max_cols <= 1 {
            return true;
        }

        if !has_th
            && (self.dom.has_attr(table_id, "cellpadding")
                || self.dom.has_attr(table_id, "cellspacing"))
        {
            // Classic HTML layout table without semantic headers.
            if self.dom.attr(table_id, "border") == Some("0") {
                return true;
            }
        }

        false
    }

    fn subtree_has_tag(&self, root: NodeId, tags: &[&str]) -> bool {
        let mut stack: Vec<NodeId> = self.dom.children(root).to_vec();
        while let Some(nid) = stack.pop() {
            if self.is_pruned(nid) {
                continue;
            }
            if let Some(t) = self.dom.tag(nid)
                && tags.contains(&t)
            {
                return true;
            }
            for &c in self.dom.children(nid) {
                stack.push(c);
            }
        }
        false
    }

    fn unwrap_layout_table(&mut self, table_id: NodeId) -> Vec<Block> {
        let mut blocks = Vec::new();
        for row in self.collect_direct_table_rows(table_id) {
            for cell in self.collect_row_cells(row) {
                blocks.extend(self.convert_children_to_blocks(cell));
            }
        }
        blocks
    }

    pub(crate) fn convert_data_table(&mut self, table_id: NodeId) -> Option<Block> {
        let rows = self.collect_direct_table_rows(table_id);
        if rows.is_empty() {
            return None;
        }

        type ParsedTableRow = (bool, Vec<(Vec<Inline>, TableAlign)>);
        let mut raw_rows: Vec<ParsedTableRow> = Vec::with_capacity(rows.len());
        let mut max_cols = 0usize;

        for row_id in rows {
            let in_thead = self.dom.parent(row_id).and_then(|p| self.dom.tag(p)) == Some("thead");
            let cells = self.collect_row_cells(row_id);
            let mut is_header_row = in_thead;
            let mut parsed_cells = Vec::new();
            let mut all_th = !cells.is_empty();

            for cell_id in cells {
                let is_th = self.dom.tag(cell_id) == Some("th");
                if !is_th {
                    all_th = false;
                }
                let align = self.detect_cell_align(cell_id);
                let inlines = self.convert_children_to_inlines(cell_id);
                let colspan = self
                    .dom
                    .attr(cell_id, "colspan")
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, 12);
                parsed_cells.push((inlines, align));
                for _ in 1..colspan {
                    parsed_cells.push((Vec::new(), align));
                }
            }
            if all_th {
                is_header_row = true;
            }
            if !parsed_cells.is_empty() {
                max_cols = max_cols.max(parsed_cells.len());
                raw_rows.push((is_header_row, parsed_cells));
            }
        }

        if raw_rows.is_empty() || max_cols == 0 {
            return None;
        }

        let mut alignments = vec![TableAlign::None; max_cols];
        for (_, row_cells) in &raw_rows {
            for (idx, (_, align)) in row_cells.iter().enumerate() {
                if *align != TableAlign::None && alignments[idx] == TableAlign::None {
                    alignments[idx] = *align;
                }
            }
        }

        let (headers_raw, body_start) = if raw_rows[0].0 {
            (raw_rows[0].1.clone(), 1)
        } else {
            // GFM tables require a header row; promote the first row cleanly.
            (raw_rows[0].1.clone(), 1)
        };

        let mut headers: Vec<Vec<Inline>> = headers_raw.into_iter().map(|(c, _)| c).collect();
        headers.resize(max_cols, Vec::new());

        let mut body_rows = Vec::new();
        for (_, row_cells) in raw_rows.into_iter().skip(body_start) {
            let mut cells: Vec<Vec<Inline>> = row_cells.into_iter().map(|(c, _)| c).collect();
            cells.resize(max_cols, Vec::new());
            body_rows.push(cells);
        }

        Some(Block::Table {
            headers,
            alignments,
            rows: body_rows,
        })
    }

    pub(crate) fn collect_direct_table_rows(&self, table_id: NodeId) -> Vec<NodeId> {
        let mut rows = Vec::new();
        for &child in self.dom.children(table_id) {
            if self.is_pruned(child) {
                continue;
            }
            match self.dom.tag(child) {
                Some("tr") => rows.push(child),
                Some("thead" | "tbody" | "tfoot") => {
                    for &grand in self.dom.children(child) {
                        if !self.is_pruned(grand) && self.dom.tag(grand) == Some("tr") {
                            rows.push(grand);
                        }
                    }
                }
                _ => {}
            }
        }
        rows
    }

    pub(crate) fn collect_row_cells(&self, row_id: NodeId) -> Vec<NodeId> {
        self.dom
            .children(row_id)
            .iter()
            .copied()
            .filter(|&c| !self.is_pruned(c) && matches!(self.dom.tag(c), Some("td" | "th")))
            .collect()
    }

    fn detect_cell_align(&self, cell_id: NodeId) -> TableAlign {
        if let Some(align) = self.dom.attr(cell_id, "align") {
            match align.trim().to_ascii_lowercase().as_str() {
                "left" => return TableAlign::Left,
                "center" => return TableAlign::Center,
                "right" => return TableAlign::Right,
                _ => {}
            }
        }
        if let Some(style) = self.dom.attr(cell_id, "style") {
            for decl in style.split(';') {
                if let Some((prop, val)) = decl.split_once(':')
                    && prop.trim().eq_ignore_ascii_case("text-align")
                {
                    match val.trim().to_ascii_lowercase().as_str() {
                        "left" => return TableAlign::Left,
                        "center" => return TableAlign::Center,
                        "right" => return TableAlign::Right,
                        _ => {}
                    }
                }
            }
        }
        TableAlign::None
    }

    // -----------------------------------------------------------------------
    // Figures & Definition Lists
    // -----------------------------------------------------------------------

    fn convert_figure(&mut self, fig_id: NodeId) -> Option<Block> {
        let mut stack = vec![fig_id];
        let mut imgs = Vec::new();
        let mut noscripts = Vec::new();

        while let Some(nid) = stack.pop() {
            if self.is_pruned(nid) {
                if self.dom.tag(nid) == Some("noscript") {
                    noscripts.push(nid);
                }
                continue;
            }
            if self.dom.tag(nid) == Some("img") {
                imgs.push(nid);
                continue;
            }
            for &child in self.dom.children(nid).iter().rev() {
                stack.push(child);
            }
        }

        // Progressive / LQIP blur placeholders (`progressiveMedia-thumbnail`, `/freeze/`,
        // `blur`) are only used when no full-resolution rendition exists.
        imgs.sort_by_key(|&img| self.is_blur_placeholder_img(img));
        let mut chosen_img: Option<(String, String, Option<String>)> = None;
        for img in imgs {
            if let Some(Inline::Image { src, alt, title }) = self.convert_img(img) {
                chosen_img = Some((src, alt, title));
                break;
            }
        }
        if chosen_img.is_none() {
            for ns in noscripts {
                if let Some(UrlOutcome::Safe(src)) = self.noscript_img_outcome(ns) {
                    let raw = self.dom.text_content(ns, None);
                    let alt = parse_raw_img_attrs(&raw)
                        .and_then(|a| a.into_iter().find(|(k, _)| k == "alt"))
                        .map(|(_, v)| collapse_ws(&v))
                        .unwrap_or_default();
                    chosen_img = Some((src, alt, None));
                    break;
                }
            }
        }

        let (src, alt, title) = chosen_img?;
        let caption = self
            .dom
            .find_first_tag(fig_id, "figcaption")
            .and_then(|cap| {
                if self.is_pruned(cap) {
                    return None;
                }
                let inlines = self.convert_children_to_inlines(cap);
                (!inlines_are_empty(&inlines)).then_some(inlines)
            });
        Some(Block::Figure {
            src,
            alt,
            title,
            caption,
        })
    }

    fn is_blur_placeholder_img(&self, img: NodeId) -> bool {
        let cls = self
            .dom
            .attr(img, "class")
            .unwrap_or("")
            .to_ascii_lowercase();
        let src = self.dom.attr(img, "src").unwrap_or("").to_ascii_lowercase();
        cls.contains("thumbnail")
            || cls.contains("placeholder")
            || cls.contains("blur")
            || cls.contains("lqip")
            || src.contains("/freeze/")
            || src.contains("q=20")
    }

    fn convert_wiki_thumb_figure(&mut self, thumb_id: NodeId) -> Option<Block> {
        let mut stack = vec![thumb_id];
        let mut chosen_img: Option<(String, String, Option<String>)> = None;
        let mut caption_node: Option<NodeId> = None;

        while let Some(nid) = stack.pop() {
            if self.is_pruned(nid) || self.dom.has_class(nid, "magnify") {
                continue;
            }
            if chosen_img.is_none() && self.dom.tag(nid) == Some("img") {
                if let Some(Inline::Image { src, alt, title }) = self.convert_img(nid) {
                    chosen_img = Some((src, alt, title));
                }
                continue;
            }
            if caption_node.is_none() && self.dom.has_class(nid, "thumbcaption") {
                caption_node = Some(nid);
                continue;
            }
            for &child in self.dom.children(nid).iter().rev() {
                stack.push(child);
            }
        }

        let (src, alt, title) = chosen_img?;
        let caption = caption_node.and_then(|cap| {
            let inlines = self.convert_children_to_inlines(cap);
            (!inlines_are_empty(&inlines)).then_some(inlines)
        });
        Some(Block::Figure {
            src,
            alt,
            title,
            caption,
        })
    }

    fn convert_definition_list(&mut self, dl_id: NodeId) -> Vec<DefinitionItem> {
        let mut items: Vec<DefinitionItem> = Vec::new();
        for &child in self.dom.children(dl_id) {
            if self.is_pruned(child) {
                continue;
            }
            match self.dom.tag(child) {
                Some("dt") => {
                    let term = self.convert_children_to_inlines(child);
                    if !inlines_are_empty(&term) {
                        items.push(DefinitionItem {
                            term,
                            definitions: Vec::new(),
                        });
                    }
                }
                Some("dd") => {
                    let blocks = self.convert_children_to_blocks(child);
                    if !blocks.is_empty() {
                        if let Some(last) = items.last_mut() {
                            last.definitions.push(blocks);
                        } else {
                            items.push(DefinitionItem {
                                term: Vec::new(),
                                definitions: vec![blocks],
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        items
    }

    // -----------------------------------------------------------------------
    // Footnotes
    // -----------------------------------------------------------------------

    fn is_footnotes_section(&self, id: NodeId) -> bool {
        if let Some(role) = self.dom.attr(id, "role")
            && role.eq_ignore_ascii_case("doc-endnotes")
        {
            return true;
        }
        if let Some(cls) = self.dom.attr(id, "class")
            && cls.split_whitespace().any(|t| {
                t.eq_ignore_ascii_case("footnotes")
                    || t.eq_ignore_ascii_case("reflist")
                    || (self.dom.tag(id) == Some("ol") && t.eq_ignore_ascii_case("references"))
            })
        {
            return true;
        }
        if let Some(id_attr) = self.dom.id_attr(id)
            && id_attr.eq_ignore_ascii_case("footnotes")
        {
            return true;
        }
        false
    }

    fn collect_footnotes_section(&mut self, sec_id: NodeId) {
        let mut stack = vec![sec_id];
        let mut li_nodes = Vec::new();
        while let Some(nid) = stack.pop() {
            if self.is_pruned(nid) {
                continue;
            }
            if self.dom.tag(nid) == Some("li") {
                li_nodes.push(nid);
                continue;
            }
            for &c in self.dom.children(nid).iter().rev() {
                stack.push(c);
            }
        }

        for (idx, li_id) in li_nodes.into_iter().enumerate() {
            let fn_id = self
                .dom
                .id_attr(li_id)
                .map(normalize_footnote_id)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| (idx + 1).to_string());
            let mut blocks = self.convert_footnote_item_blocks(li_id);
            strip_footnote_backlinks(&mut blocks);
            if !blocks.is_empty() {
                self.footnotes
                    .push(FootnoteDefinition { id: fn_id, blocks });
            }
        }
    }

    fn collect_substack_footnote(&mut self, div_id: NodeId) {
        let mut number = None;
        let mut content = None;
        for &c in self.dom.children(div_id) {
            if self.is_pruned(c) {
                continue;
            }
            if self.dom.has_class(c, "footnote-number") {
                number = self
                    .dom
                    .id_attr(c)
                    .map(normalize_footnote_id)
                    .filter(|s| !s.is_empty())
                    .or_else(|| Some(collapse_ws(&self.dom.text_content(c, Some(self.pruned)))));
            } else if self.dom.has_class(c, "footnote-content") {
                content = Some(c);
            }
        }
        let Some(content) = content else {
            return;
        };
        let fn_id = number
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| (self.footnotes.len() + 1).to_string());
        let blocks = self.convert_children_to_blocks(content);
        if !blocks.is_empty() {
            self.footnotes
                .push(FootnoteDefinition { id: fn_id, blocks });
        }
    }

    fn convert_footnote_item_blocks(&mut self, li_id: NodeId) -> Vec<Block> {
        self.convert_children_to_blocks(li_id)
    }

    fn try_extract_footnote_ref(&self, sup_id: NodeId) -> Option<String> {
        let mut anchor = None;
        for &child in self.dom.children(sup_id) {
            if self.is_pruned(child) {
                continue;
            }
            if self.dom.tag(child) == Some("a") {
                if anchor.is_some() {
                    return None;
                }
                anchor = Some(child);
            } else if let NodeKind::Text(t) = &self.dom.nodes[child.0].kind
                && !t.trim().is_empty()
            {
                return None;
            }
        }
        self.try_extract_footnote_ref_anchor(anchor?)
    }

    fn try_extract_footnote_ref_anchor(&self, a_id: NodeId) -> Option<String> {
        let href = self.dom.attr(a_id, "href")?.trim();
        let target = if let Some(frag) = href.strip_prefix('#') {
            frag
        } else if let Some((before, frag)) = href.split_once('#') {
            // Support live DOM snapshots where `el.href` resolved `#fn1` / `#cite_note-1`
            // into a full same-document URL.
            let same_doc = self.base_url.is_some_and(|base| {
                let mut base_no_frag = base.clone();
                base_no_frag.set_fragment(None);
                before == base_no_frag.as_str()
            });
            if !same_doc {
                return None;
            }
            frag
        } else {
            return None;
        };

        // Never treat footnote backlinks (`#fnref1`, `#cite_ref-1`, `↩`, `^`, `footnote-backref`) as references.
        if target.starts_with("fnref")
            || target.starts_with("cite_ref")
            || target.starts_with("footnote-anchor")
            || self.dom.has_class(a_id, "footnote-backref")
            || self.dom.has_attr(a_id, "data-footnote-backref")
            || self.dom.attr(a_id, "role") == Some("doc-backlink")
        {
            return None;
        }
        let anchor_text = self.dom.text_content(a_id, Some(self.pruned));
        if matches!(anchor_text.trim(), "↩" | "↩︎" | "↩️" | "↑" | "^") {
            return None;
        }
        let is_wiki_ref = target.starts_with("cite_note-")
            || self
                .dom
                .parent(a_id)
                .is_some_and(|p| self.dom.has_class(p, "reference"));
        let is_fn_href = target.starts_with("fn")
            || target.starts_with("footnote-")
            || self.dom.has_class(a_id, "footnote-anchor")
            || target.starts_with("user-content-fn")
            || is_wiki_ref
            || self.dom.attr(a_id, "role") == Some("doc-noteref")
            || self.dom.has_class(a_id, "footnote-ref");
        if !is_fn_href {
            return None;
        }
        let cleaned = normalize_footnote_id(target);
        (!cleaned.is_empty()).then_some(cleaned)
    }
}

fn clean_extracted_tex(raw: &str) -> String {
    let mut s = raw.trim();
    // MediaWiki wraps TeX annotations as `{\displaystyle ...}` or `{\textstyle ...}`.
    for prefix in [
        "{\\displaystyle",
        "{\\textstyle",
        "{\\scriptstyle",
        "{\\scriptscriptstyle",
    ] {
        if let Some(rest) = s.strip_prefix(prefix)
            && let Some(inner) = rest.strip_suffix('}')
        {
            s = inner.trim();
            break;
        }
    }
    s.to_owned()
}

fn normalize_footnote_id(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_start_matches("user-content-")
        .trim_start_matches("footnote-anchor-")
        .trim_start_matches("footnote-")
        .trim_start_matches("cite_note-")
        .trim_start_matches("cite_ref-")
        .trim_start_matches("fnref")
        .trim_start_matches("fn")
        .trim_start_matches(['-', ':', '_']);
    if trimmed.is_empty() {
        raw.trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn strip_footnote_backlinks(blocks: &mut [Block]) {
    for block in blocks.iter_mut() {
        if let Block::Paragraph(inlines) = block {
            inlines.retain(|inl| match inl {
                Inline::Link { content, .. } => {
                    let txt = inlines_plain_text(content);
                    let t = txt.trim();
                    !matches!(t, "↩" | "↩︎" | "↩️" | "↑" | "^" | "Back" | "back")
                }
                _ => true,
            });
            // Trim trailing space left behind before the removed backlink.
            while let Some(Inline::Text(t)) = inlines.last_mut() {
                let trimmed = t.trim_end();
                if trimmed.is_empty() {
                    inlines.pop();
                } else {
                    *t = trimmed.to_owned();
                    break;
                }
            }
        }
    }
}

fn normalize_code_lang(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| {
            !c.is_ascii_alphanumeric() && c != '+' && c != '#' && c != '-' && c != '_'
        })
        .to_ascii_lowercase();
    if cleaned.is_empty()
        || matches!(
            cleaned.as_str(),
            "none" | "plain" | "plaintext" | "text" | "nohighlight"
        )
    {
        return None;
    }
    let mapped = match cleaned.as_str() {
        "rs" => "rust",
        "js" => "javascript",
        "ts" => "typescript",
        "py" => "python",
        "shell" | "zsh" => "sh",
        "yml" => "yaml",
        "c++" => "cpp",
        other => other,
    };
    Some(mapped.to_owned())
}

fn push_collapsed_text(out: &mut Vec<Inline>, raw: &str) {
    if raw.is_empty() {
        return;
    }
    let collapsed = strip_invisible_and_collapse(raw, false);
    if collapsed.is_empty() {
        return;
    }
    if let Some(Inline::Text(prev)) = out.last_mut() {
        if prev.ends_with(' ') && collapsed.starts_with(' ') {
            prev.push_str(&collapsed[1..]);
        } else {
            prev.push_str(&collapsed);
        }
    } else {
        out.push(Inline::Text(collapsed));
    }
}

pub(crate) fn normalize_inlines(inlines: Vec<Inline>) -> Vec<Inline> {
    // Coalesce any adjacent `Inline::Text` nodes and collapse boundary double spaces.
    let mut merged: Vec<Inline> = Vec::with_capacity(inlines.len());
    for inl in inlines {
        match inl {
            Inline::Text(t) => {
                if t.is_empty() {
                    continue;
                }
                if let Some(Inline::Text(prev)) = merged.last_mut() {
                    if prev.ends_with(' ') && t.starts_with(' ') {
                        prev.push_str(&t[1..]);
                    } else {
                        prev.push_str(&t);
                    }
                } else {
                    merged.push(Inline::Text(t));
                }
            }
            other => merged.push(other),
        }
    }
    let mut inlines = merged;
    // Trim leading whitespace from first text node.
    while let Some(first) = inlines.first_mut() {
        if let Inline::Text(t) = first {
            let trimmed = t.trim_start();
            if trimmed.is_empty() {
                inlines.remove(0);
            } else {
                *t = trimmed.to_owned();
                break;
            }
        } else {
            break;
        }
    }
    // Trim trailing whitespace from last text node.
    while let Some(last) = inlines.last_mut() {
        if let Inline::Text(t) = last {
            let trimmed = t.trim_end();
            if trimmed.is_empty() {
                inlines.pop();
            } else {
                *t = trimmed.to_owned();
                break;
            }
        } else {
            break;
        }
    }
    inlines
}

pub(crate) fn flush_inlines_as_paragraph(pending: &mut Vec<Inline>, blocks: &mut Vec<Block>) {
    if pending.is_empty() {
        return;
    }
    let taken = normalize_inlines(std::mem::take(pending));
    if !inlines_are_empty(&taken) {
        blocks.push(Block::Paragraph(taken));
    }
}

pub(crate) fn inlines_are_empty(inlines: &[Inline]) -> bool {
    inlines.iter().all(|i| match i {
        Inline::Text(t) => t.trim().is_empty(),
        Inline::SoftBreak | Inline::HardBreak => true,
        _ => false,
    })
}

pub(crate) fn inlines_plain_text(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inl in inlines {
        match inl {
            Inline::Text(t) | Inline::Code(t) | Inline::MathInline(t) => out.push_str(t),
            Inline::Emphasis(c) | Inline::Strong(c) | Inline::Strikethrough(c) => {
                out.push_str(&inlines_plain_text(c));
            }
            Inline::Link { content, .. } => out.push_str(&inlines_plain_text(content)),
            Inline::Image { alt, .. } => out.push_str(alt),
            Inline::FootnoteRef(id) => {
                out.push_str("[^");
                out.push_str(id);
                out.push(']');
            }
            Inline::SoftBreak | Inline::HardBreak => out.push(' '),
        }
    }
    out
}

/// Block-level HTML elements (used to keep word boundaries when they are flattened into
/// inline content).
fn is_block_level_tag(tag: &str) -> bool {
    matches!(
        tag,
        "div"
            | "p"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "aside"
            | "nav"
            | "li"
            | "ul"
            | "ol"
            | "dl"
            | "dt"
            | "dd"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "figure"
            | "figcaption"
            | "blockquote"
            | "address"
    )
}

/// Minimal attribute parser for the first `<img …>` tag inside raw `<noscript>` text.
fn parse_raw_img_attrs(raw: &str) -> Option<Vec<(String, String)>> {
    let lower = raw.to_ascii_lowercase();
    let start = lower.find("<img")?;
    let rest = &raw[start + 4..];
    let end = rest.find('>').unwrap_or(rest.len());
    let tag_body = &rest[..end];
    let bytes = tag_body.as_bytes();
    let mut attrs = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if name_start == i {
            break;
        }
        let name = tag_body[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let v_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = tag_body[v_start..i].to_owned();
                i += 1;
            } else {
                let v_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = tag_body[v_start..i].to_owned();
            }
        }
        attrs.push((name, decode_basic_entities(&value)));
    }
    (!attrs.is_empty()).then_some(attrs)
}

fn decode_basic_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    raw.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}
