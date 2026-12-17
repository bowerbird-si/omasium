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
use crate::metadata::collapse_ws;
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

                // Strip standalone UI buttons ("Copy", "Copied", "Edit") outside prose.
                if tag == "button" && self.is_chrome_button(id) {
                    return;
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
                            .map(str::to_owned);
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
                        if self.is_layout_table(id) {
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
                        } else {
                            let fallback = self.convert_children_to_blocks(id);
                            blocks.extend(fallback);
                        }
                    }
                    "dl" => {
                        flush_inlines_as_paragraph(pending_inlines, blocks);
                        let dl = self.convert_definition_list(id);
                        if !dl.is_empty() {
                            blocks.push(Block::DefinitionList(dl));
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

    fn convert_heading_inlines(&mut self, heading: NodeId) -> Vec<Inline> {
        let mut out = Vec::new();
        for &child in self.dom.children(heading) {
            if self.is_heading_permalink_chrome(child) {
                continue;
            }
            self.collect_node_into_inlines(child, &mut out);
        }
        normalize_inlines(out)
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
        let srcset = self.dom.attr(id, "srcset");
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

        match pick_best_image_src(
            src,
            srcset,
            data_src,
            self.base_url,
            self.options.strip_tracking_params,
        ) {
            UrlOutcome::Safe(resolved) => Some(Inline::Image {
                src: resolved,
                alt,
                title,
            }),
            UrlOutcome::BlockedScheme => {
                self.sanitized_urls += 1;
                None
            }
            UrlOutcome::Empty => None,
        }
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
                for &child in self.dom.children(id) {
                    self.collect_code_text(child, out);
                }
            }
            _ => {}
        }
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
            if lower.contains("copy") || lower.contains("share") || lower.contains("reaction") {
                return true;
            }
        }
        let text = collapse_ws(&self.dom.text_content(id, Some(self.pruned))).to_ascii_lowercase();
        matches!(
            text.as_str(),
            "" | "copy" | "copied" | "copy code" | "edit" | "run" | "share" | "subscribe"
        )
    }

    // -----------------------------------------------------------------------
    // Math (KaTeX & MathJax)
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
            let tex = self.dom.text_content(id, None).trim().to_owned();
            return (!tex.is_empty()).then_some(tex);
        }
        if self.dom.has_class(id, "katex-display")
            || (tag == "math"
                && self
                    .dom
                    .attr(id, "display")
                    .is_some_and(|d| d.eq_ignore_ascii_case("block")))
            || (self.dom.has_class(id, "math-display") && self.dom.has_attr(id, "data-latex"))
        {
            return self.find_tex_annotation(id);
        }
        None
    }

    fn try_extract_inline_math(&self, id: NodeId) -> Option<String> {
        let tag = self.dom.tag(id)?;
        if tag == "script" && is_math_tex_script(self.dom, id) {
            let tex = self.dom.text_content(id, None).trim().to_owned();
            return (!tex.is_empty()).then_some(tex);
        }
        if self.dom.has_class(id, "katex") || tag == "math" || self.dom.has_attr(id, "data-latex") {
            return self.find_tex_annotation(id);
        }
        None
    }

    fn find_tex_annotation(&self, root: NodeId) -> Option<String> {
        if let Some(latex) = self.dom.attr(root, "data-latex") {
            let t = latex.trim();
            if !t.is_empty() {
                return Some(t.to_owned());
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
                    let tex = self.dom.text_content(nid, None).trim().to_owned();
                    if !tex.is_empty() {
                        return Some(tex);
                    }
                }
                if tag == "math"
                    && alttext_fallback.is_none()
                    && let Some(alt) = self.dom.attr(nid, "alttext")
                {
                    let trimmed = alt.trim();
                    if !trimmed.is_empty() {
                        alttext_fallback = Some(trimmed.to_owned());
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

    pub(crate) fn is_layout_table(&self, table_id: NodeId) -> bool {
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
        let img_id = self.dom.find_first_tag(fig_id, "img")?;
        if self.is_pruned(img_id) {
            return None;
        }
        let Inline::Image { src, alt, title } = self.convert_img(img_id)? else {
            return None;
        };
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
            && cls
                .split_whitespace()
                .any(|t| t.eq_ignore_ascii_case("footnotes"))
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
        let target = href.strip_prefix('#')?;
        // Never treat footnote backlinks (`#fnref1`, `↩`, `footnote-backref`) as references.
        if target.starts_with("fnref")
            || self.dom.has_class(a_id, "footnote-backref")
            || self.dom.has_attr(a_id, "data-footnote-backref")
            || self.dom.attr(a_id, "role") == Some("doc-backlink")
        {
            return None;
        }
        let anchor_text = self.dom.text_content(a_id, Some(self.pruned));
        if matches!(anchor_text.trim(), "↩" | "↩︎" | "↩️" | "↑") {
            return None;
        }
        let is_fn_href = target.starts_with("fn")
            || target.starts_with("user-content-fn")
            || self.dom.attr(a_id, "role") == Some("doc-noteref")
            || self.dom.has_class(a_id, "footnote-ref");
        if !is_fn_href {
            return None;
        }
        let cleaned = normalize_footnote_id(target);
        (!cleaned.is_empty()).then_some(cleaned)
    }
}

fn normalize_footnote_id(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_start_matches("user-content-")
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
                    !matches!(t, "↩" | "↩︎" | "↩️" | "↑" | "Back" | "back")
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
    let mut collapsed = String::with_capacity(raw.len());
    let mut prev_ws = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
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

pub(crate) fn normalize_inlines(mut inlines: Vec<Inline>) -> Vec<Inline> {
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
