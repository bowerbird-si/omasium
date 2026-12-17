//! Native GPUI Reader Mode, `DocumentAst` block/inline renderer, offline `.md`
//! Reading List parser, and `Copy as Markdown` emitter (`docs/reader.md`).
//!
//! Renders `omasium_extract::DocumentAst` natively in GPUI using the live Omarchy
//! theme (`theme.rs`) with zero Chromium renderers for offline Reading List items
//! and instant zero-reload switching between Rendered, Raw Markdown (`Ctrl+Alt+M`),
//! and Live Page (`Ctrl+Alt+R`). Also powers live split Markdown preview inside the
//! Maximized `Note` tab (`Ctrl+Alt+E`).

use std::cell::Cell;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{
    AnyElement, App, Context, Entity, FontStyle, FontWeight, HighlightStyle, InteractiveText,
    RenderOnce, Role, ScrollHandle, SharedString, StrikethroughStyle, StyledText, UnderlineStyle,
    Window, div, point, prelude::*, px, relative, rgb,
};
use omasium::Route;
use omasium::accessibility::{A11yDocumentState, A11yRole};
use omasium_config::{
    PanelTab, ReaderConfig, ReaderCopyFormat, ReaderDefaultMode, ReaderFontFamily,
};
use omasium_extract::{
    AdapterKind, AlertKind, Block, Confidence, DocumentAst, DocumentMetadata, ExtractMode,
    ExtractOptions, ExtractResult, ExtractionReport, HeaderFormat, HeadingOutlineEntry, Inline,
    ListItem, TableAlign, emit_markdown, extract_html,
};

use crate::{Shell, Theme};

use super::cef_engine::Page;
use super::icons::keybind_tooltip;
use super::origin::{canonical_url, host_from_url};

/// Minimum and maximum adjustable Reader typography size (`[` / `]`).
pub const READER_MIN_FONT_SIZE: f32 = 12.0;
pub const READER_MAX_FONT_SIZE: f32 = 28.0;

/// Active view mode inside Native GPUI Reader Mode (`docs/reader.md` §3 & §6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReaderViewMode {
    #[default]
    Rendered,
    RawMarkdown,
}

/// Backing content source for a tab in Native GPUI Reader Mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReaderSource {
    /// Compiled local `omasium://` fixture HTML (`journal`, `draft`, `geometry`, `controls`).
    LocalFixture(Route),
    /// HTML snapshot synthesized from a live tab (e.g., AX tree or native page).
    LiveHtml {
        url: String,
        title: String,
        html: String,
    },
    /// Plain-text local `.md` file from the Reading List (opens with 0 Chromium renderers!).
    OfflineReadingFile {
        path: PathBuf,
        url: String,
        raw_markdown: String,
    },
}

/// Per-tab Native GPUI Reader Mode state.
#[derive(Clone, Debug)]
pub struct ReaderTabState {
    pub view_mode: ReaderViewMode,
    pub extract_mode: ExtractMode,
    pub source: ReaderSource,
    pub result: ExtractResult,
    pub font_size: f32,
    pub measure_ch: u32,
    pub font_family: ReaderFontFamily,
    /// Currently selected/focused heading index synced with `About` Reader Outline TOC.
    pub selected_heading: Option<usize>,
    /// True when the tab's backing Chromium CEF view is hidden (`WasHidden(true)`).
    pub cef_hidden: bool,
    pub(crate) scroll_handle: ScrollHandle,
    last_scrolled_heading: Cell<Option<usize>>,
}

impl ReaderTabState {
    /// Build a Reader state from `source` using `config` typography and mode defaults.
    #[must_use]
    pub fn from_source(source: ReaderSource, config: &ReaderConfig, cef_hidden: bool) -> Self {
        let extract_mode = match config.default_mode {
            ReaderDefaultMode::Article => ExtractMode::Article,
            ReaderDefaultMode::Full => ExtractMode::Full,
        };
        let result = extract_from_source(&source, extract_mode, config);
        Self {
            view_mode: ReaderViewMode::Rendered,
            extract_mode,
            source,
            result,
            font_size: (config.font_size as f32).clamp(READER_MIN_FONT_SIZE, READER_MAX_FONT_SIZE),
            measure_ch: parse_measure_ch(&config.measure),
            font_family: config.font_family,
            selected_heading: None,
            cef_hidden,
            scroll_handle: ScrollHandle::new(),
            last_scrolled_heading: Cell::new(None),
        }
    }

    /// Re-extract the current source when switching between `Article` and `Full` modes.
    pub fn set_extract_mode(&mut self, mode: ExtractMode, config: &ReaderConfig) {
        if self.extract_mode == mode {
            return;
        }
        self.extract_mode = mode;
        self.result = extract_from_source(&self.source, mode, config);
        self.selected_heading = None;
        self.last_scrolled_heading.set(None);
        self.scroll_handle.set_offset(point(px(0.), px(0.)));
    }

    /// Toggle cleanly between Rendered AST view and Raw Markdown view (`Ctrl+Alt+M`).
    pub fn toggle_view_mode(&mut self) -> ReaderViewMode {
        self.view_mode = match self.view_mode {
            ReaderViewMode::Rendered => ReaderViewMode::RawMarkdown,
            ReaderViewMode::RawMarkdown => ReaderViewMode::Rendered,
        };
        self.last_scrolled_heading.set(None);
        self.scroll_handle.set_offset(point(px(0.), px(0.)));
        self.view_mode
    }

    /// Adjust Reader typography size (`[` / `]`), clamped to `12..=28 px`.
    pub fn adjust_font_size(&mut self, delta: f32) -> f32 {
        self.font_size = (self.font_size + delta).clamp(READER_MIN_FONT_SIZE, READER_MAX_FONT_SIZE);
        self.font_size
    }

    /// Toggle Sans / Serif reading typeface.
    pub fn toggle_font_family(&mut self) {
        self.font_family = match self.font_family {
            ReaderFontFamily::Sans => ReaderFontFamily::Serif,
            ReaderFontFamily::Serif => ReaderFontFamily::Sans,
        };
    }

    /// Select a heading from the Outline TOC and force scrolling to it on next render.
    pub fn select_heading(&mut self, heading_idx: usize) {
        self.selected_heading = Some(heading_idx);
        self.view_mode = ReaderViewMode::Rendered;
        self.last_scrolled_heading.set(None);
    }

    /// Formatted Markdown payload honoring `reader.copy_format` for `Ctrl+Shift+M`.
    #[must_use]
    pub fn markdown_for_copy(&self, copy_format: ReaderCopyFormat) -> String {
        format_copy_markdown(&self.result.document, copy_format)
    }

    /// True if this Reader view was opened from an offline Reading List `.md` file
    /// with zero backing Chromium renderers.
    #[must_use]
    pub const fn is_offline_file(&self) -> bool {
        matches!(self.source, ReaderSource::OfflineReadingFile { .. })
    }
}

/// Return the embedded fixture HTML for compiled local `omasium://` routes.
#[must_use]
pub fn embedded_fixture_html(route: &Route) -> Option<&'static str> {
    match route {
        Route::Journal => Some(include_str!("../../../../fixtures/journal.html")),
        Route::Draft => Some(include_str!("../../../../fixtures/draft.html")),
        Route::Geometry => Some(include_str!("../../../../fixtures/geometry.html")),
        Route::Controls => Some(include_str!("../../../../fixtures/controls.html")),
        Route::Web(_) => None,
    }
}

/// Parse `"68ch"` -> `68` (clamped `56..=84`, default `68`).
#[must_use]
pub fn parse_measure_ch(measure: &str) -> u32 {
    measure
        .trim()
        .strip_suffix("ch")
        .and_then(|n| n.parse::<u32>().ok())
        .map(|n| n.clamp(56, 84))
        .unwrap_or(68)
}

/// Format a [`DocumentAst`] into GFM Markdown honoring `reader.copy_format`.
#[must_use]
pub fn format_copy_markdown(doc: &DocumentAst, copy_format: ReaderCopyFormat) -> String {
    let header = match copy_format {
        ReaderCopyFormat::SourceHeader => HeaderFormat::SourceHeader,
        ReaderCopyFormat::Frontmatter => HeaderFormat::Frontmatter,
        ReaderCopyFormat::Body => HeaderFormat::None,
    };
    emit_markdown(doc, header)
}

/// Synthesize clean semantic HTML from a live tab's accessibility tree (`A11yDocumentState`)
/// so arbitrary live web pages extract cleanly through `omasium-extract`.
#[must_use]
pub fn html_from_a11y_tree(title: &str, url: &str, a11y: &A11yDocumentState) -> String {
    let escaped_title = escape_html(if title.trim().is_empty() { url } else { title });
    let mut body = String::new();
    let mut emitted_nodes = 0usize;

    if let Some(main_id) = a11y.main_tree_id()
        && let Some(tree) = a11y.trees().get(main_id)
        && let Some(root_id) = tree.root_id
    {
        let mut visited = std::collections::BTreeSet::new();
        let mut stack = vec![root_id];
        while let Some(node_id) = stack.pop() {
            if !visited.insert(node_id) {
                continue;
            }
            let Some(node) = tree.nodes.get(&node_id) else {
                continue;
            };
            if node.ignored {
                for &child in node.child_ids.iter().rev() {
                    stack.push(child);
                }
                continue;
            }
            let name = node.name.as_deref().unwrap_or("").trim();
            match &node.role {
                A11yRole::Heading => {
                    if !name.is_empty() {
                        body.push_str("<h2>");
                        body.push_str(&escape_html(name));
                        body.push_str("</h2>\n");
                        emitted_nodes += 1;
                        continue;
                    }
                }
                A11yRole::Paragraph => {
                    let text = collect_a11y_subtree_text(tree, node_id);
                    if !text.is_empty() {
                        body.push_str("<p>");
                        body.push_str(&escape_html(&text));
                        body.push_str("</p>\n");
                        emitted_nodes += 1;
                        continue;
                    }
                }
                A11yRole::Link => {
                    if !name.is_empty() {
                        body.push_str("<p><a href=\"");
                        body.push_str(&escape_html(url));
                        body.push_str("\">");
                        body.push_str(&escape_html(name));
                        body.push_str("</a></p>\n");
                        emitted_nodes += 1;
                        continue;
                    }
                }
                A11yRole::StaticText if !name.is_empty() && name.len() > 2 => {
                    body.push_str("<p>");
                    body.push_str(&escape_html(name));
                    body.push_str("</p>\n");
                    emitted_nodes += 1;
                    continue;
                }
                _ => {}
            }
            for &child in node.child_ids.iter().rev() {
                stack.push(child);
            }
        }
    }

    if emitted_nodes == 0 {
        body.push_str("<p>Live page snapshot for ");
        body.push_str(&escape_html(url));
        body.push_str(
            ". Toggle Live page (Ctrl+Alt+R) to interact with the full Chromium surface, or save an article to your local Reading List for offline Markdown reading.</p>\n",
        );
    }

    format!(
        "<!doctype html><html><head><title>{escaped_title}</title></head><body><article><h1>{escaped_title}</h1>\n{body}</article></body></html>"
    )
}

fn collect_a11y_subtree_text(
    tree: &omasium::accessibility::A11yFrameTree,
    start_id: i32,
) -> String {
    let mut parts = Vec::new();
    let mut visited = std::collections::BTreeSet::new();
    let mut stack = vec![start_id];
    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        let Some(node) = tree.nodes.get(&id) else {
            continue;
        };
        if let Some(name) = node.name.as_deref().map(str::trim)
            && !name.is_empty()
            && (node.child_ids.is_empty() || matches!(node.role, A11yRole::StaticText))
        {
            parts.push(name.to_owned());
            continue;
        }
        for &child in node.child_ids.iter().rev() {
            stack.push(child);
        }
    }
    parts.join(" ")
}

/// Extract a [`ReaderSource`] into an [`ExtractResult`].
#[must_use]
pub fn extract_from_source(
    source: &ReaderSource,
    mode: ExtractMode,
    config: &ReaderConfig,
) -> ExtractResult {
    match source {
        ReaderSource::LocalFixture(route) => {
            let html = embedded_fixture_html(route).unwrap_or("");
            let opts = ExtractOptions {
                mode,
                base_url: Some(route.url().to_owned()),
                header: HeaderFormat::None,
                strip_tracking_params: config.strip_tracking_params,
                ..Default::default()
            };
            extract_html(html, &opts).unwrap_or_else(|_| {
                fallback_extract_result(route.url(), route.url(), mode, "Failed to extract fixture")
            })
        }
        ReaderSource::LiveHtml { url, title, html } => {
            let base = if url.starts_with("http://") || url.starts_with("https://") {
                Some(url.clone())
            } else {
                None
            };
            let opts = ExtractOptions {
                mode,
                base_url: base,
                header: HeaderFormat::None,
                strip_tracking_params: config.strip_tracking_params,
                ..Default::default()
            };
            let mut res = extract_html(html, &opts)
                .unwrap_or_else(|_| fallback_extract_result(title, url, mode, html));
            if res.document.metadata.title.is_none() && !title.trim().is_empty() {
                res.document.metadata.title = Some(title.clone());
            }
            if res.document.metadata.url.is_none() && !url.trim().is_empty() {
                res.document.metadata.url = Some(url.clone());
            }
            res
        }
        ReaderSource::OfflineReadingFile {
            path,
            url,
            raw_markdown,
        } => {
            let fallback_title = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Reading List Article");
            parse_markdown_to_extract_result(raw_markdown, fallback_title, Some(url.as_str()))
        }
    }
}

fn fallback_extract_result(
    title: &str,
    url: &str,
    mode: ExtractMode,
    body_text: &str,
) -> ExtractResult {
    let doc = DocumentAst {
        metadata: DocumentMetadata {
            title: Some(title.to_owned()),
            url: Some(url.to_owned()),
            canonical_url: Some(canonical_url(url)),
            site: Some(host_from_url(url)),
            word_count: body_text.split_whitespace().count(),
            reading_time_min: 1,
            adapter: AdapterKind::Generic,
            mode,
            ..Default::default()
        },
        blocks: vec![Block::Paragraph(vec![Inline::Text(body_text.to_owned())])],
        footnotes: Vec::new(),
    };
    let markdown = emit_markdown(&doc, HeaderFormat::None);
    let word_count = doc.metadata.word_count;
    ExtractResult {
        document: doc,
        markdown,
        report: ExtractionReport {
            mode,
            adapter: AdapterKind::Generic,
            confidence: Confidence::Low,
            stripped_nodes: 0,
            stripped_hidden_nodes: 0,
            sanitized_urls: 0,
            omitted_cross_origin_frames: Vec::new(),
            word_count,
            reading_time_min: 1,
            headings: Vec::new(),
        },
    }
}

/// Parse plain UTF-8 Markdown (with optional YAML frontmatter) into a typed
/// [`DocumentAst`] + [`ExtractResult`] for BOTH:
/// 1. Offline Reading List `.md` files (0 Chromium renderers!).
/// 2. Live split Markdown preview inside the Maximized `Note` tab (`Ctrl+Alt+E`).
#[must_use]
pub fn parse_markdown_to_extract_result(
    raw_markdown: &str,
    fallback_title: &str,
    fallback_url: Option<&str>,
) -> ExtractResult {
    let (mut metadata, body) = split_yaml_frontmatter(raw_markdown);
    if metadata.url.is_none()
        && let Some(u) = fallback_url
        && !u.trim().is_empty()
    {
        metadata.url = Some(u.to_owned());
        metadata.canonical_url = Some(canonical_url(u));
        let host = host_from_url(u);
        if !host.is_empty() {
            metadata.site = Some(host);
        }
    }

    let blocks = parse_markdown_blocks(body);
    let mut headings = Vec::new();
    let mut word_count = 0usize;
    for block in &blocks {
        collect_block_stats(block, &mut headings, &mut word_count);
    }
    if metadata.title.is_none() {
        metadata.title = headings
            .first()
            .map(|h| h.text.clone())
            .or_else(|| (!fallback_title.trim().is_empty()).then(|| fallback_title.to_owned()));
    }
    let reading_time_min = ((word_count as f32) / 220.0).ceil().max(1.0) as u32;
    metadata.word_count = word_count;
    metadata.reading_time_min = reading_time_min;
    metadata.adapter = AdapterKind::Article;
    metadata.mode = ExtractMode::Article;

    let document = DocumentAst {
        metadata,
        blocks,
        footnotes: Vec::new(),
    };
    let report = ExtractionReport {
        mode: ExtractMode::Article,
        adapter: AdapterKind::Article,
        confidence: Confidence::High,
        stripped_nodes: 0,
        stripped_hidden_nodes: 0,
        sanitized_urls: 0,
        omitted_cross_origin_frames: Vec::new(),
        word_count,
        reading_time_min,
        headings,
    };
    ExtractResult {
        document,
        markdown: body.to_owned(),
        report,
    }
}

/// Write an extracted article as canonical UTF-8 Markdown + YAML frontmatter
/// into `reading_dir` (`docs/reader.md` §5).
///
/// Omits profile/workspace metadata when saving from a Private window (after
/// explicit human consent).
pub fn save_article_to_reading_list_file(
    result: &ExtractResult,
    reading_dir: &Path,
    now_date: &str,
) -> Result<(PathBuf, String), String> {
    fs::create_dir_all(reading_dir)
        .map_err(|err| format!("failed to create reading-list dir: {err}"))?;
    let title = result
        .document
        .metadata
        .title
        .as_deref()
        .unwrap_or("saved-article");
    let slug = slugify_title(title);
    let filename = format!("{now_date}-{slug}.md");
    let path = reading_dir.join(filename);
    let markdown = emit_markdown(&result.document, HeaderFormat::Frontmatter);
    fs::write(&path, &markdown).map_err(|err| {
        format!(
            "failed to write reading-list file {}: {err}",
            path.display()
        )
    })?;
    Ok((path, markdown))
}

fn slugify_title(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "article".to_owned()
    } else {
        out
    }
}

fn split_yaml_frontmatter(raw: &str) -> (DocumentMetadata, &str) {
    let mut meta = DocumentMetadata::default();
    let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    else {
        return (meta, raw);
    };
    let Some(end_idx) = rest.find("\n---\n").or_else(|| rest.find("\n---\r\n")) else {
        return (meta, raw);
    };
    let fm = &rest[..end_idx];
    let after = &rest[end_idx + 5..];
    for line in fm.lines() {
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim().trim_matches('"').trim_matches('\'').to_owned();
        if val.is_empty() {
            continue;
        }
        match key {
            "title" => meta.title = Some(val),
            "url" => meta.url = Some(val),
            "canonical_url" => meta.canonical_url = Some(val),
            "site" => meta.site = Some(val),
            "author" => meta.author = Some(val),
            "published" => meta.published = Some(val),
            "saved_at" => meta.saved_at = Some(val),
            _ => {}
        }
    }
    (meta, after.trim_start_matches(['\r', '\n']))
}

fn parse_markdown_blocks(md: &str) -> Vec<Block> {
    let lines: Vec<&str> = md.lines().collect();
    let mut i = 0usize;
    let mut blocks = Vec::new();

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block (``` or ```` or ~~~).
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fence_char = trimmed.chars().next().unwrap();
            let fence_len = trimmed.chars().take_while(|&c| c == fence_char).count();
            let lang = trimmed[fence_len..].trim();
            let language = (!lang.is_empty()).then(|| lang.to_owned());
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                let candidate = lines[i].trim();
                if candidate.chars().all(|c| c == fence_char) && candidate.len() >= fence_len {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(Block::CodeBlock {
                language,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Display math block ($$ ... $$).
        if trimmed.starts_with("$$") {
            let rest = trimmed.trim_start_matches("$$").trim();
            if let Some(inline_tex) = rest.strip_suffix("$$")
                && !inline_tex.trim().is_empty()
            {
                blocks.push(Block::MathBlock {
                    tex: inline_tex.trim().to_owned(),
                });
                i += 1;
                continue;
            }
            i += 1;
            let mut tex_lines = Vec::new();
            while i < lines.len() {
                if lines[i].trim() == "$$" {
                    i += 1;
                    break;
                }
                tex_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(Block::MathBlock {
                tex: tex_lines.join("\n"),
            });
            continue;
        }

        // Thematic break (`---`, `***`, `___`).
        if (trimmed.len() >= 3)
            && (trimmed.chars().all(|c| c == '-' || c == ' ')
                && trimmed.chars().filter(|&c| c == '-').count() >= 3
                || trimmed.chars().all(|c| c == '*' || c == ' ')
                    && trimmed.chars().filter(|&c| c == '*').count() >= 3
                || trimmed.chars().all(|c| c == '_' || c == ' ')
                    && trimmed.chars().filter(|&c| c == '_').count() >= 3)
        {
            blocks.push(Block::ThematicBreak);
            i += 1;
            continue;
        }

        // ATX Heading (`#`..`######`).
        if trimmed.starts_with('#') {
            let level = trimmed.chars().take_while(|&c| c == '#').count();
            if (1..=6).contains(&level)
                && trimmed
                    .as_bytes()
                    .get(level)
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                let text = trimmed[level..].trim().trim_end_matches('#').trim();
                blocks.push(Block::Heading {
                    level: level as u8,
                    id: Some(slugify_title(text)),
                    content: parse_inline_markdown(text),
                });
                i += 1;
                continue;
            }
        }

        // Blockquote or GFM Alert (`> [!NOTE]`).
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let stripped = lines[i]
                    .trim_start()
                    .strip_prefix('>')
                    .unwrap_or("")
                    .strip_prefix(' ')
                    .unwrap_or_else(|| lines[i].trim_start().strip_prefix('>').unwrap_or(""));
                quote_lines.push(stripped);
                i += 1;
            }
            if let Some(first) = quote_lines.first().copied()
                && let Some(kind) = parse_gfm_alert_tag(first.trim())
            {
                let inner_md = quote_lines[1..].join("\n");
                let inner_blocks = parse_markdown_blocks(&inner_md);
                blocks.push(Block::Alert {
                    kind,
                    blocks: inner_blocks,
                });
            } else {
                let inner_md = quote_lines.join("\n");
                blocks.push(Block::BlockQuote(parse_markdown_blocks(&inner_md)));
            }
            continue;
        }

        // GFM pipe table (`| a | b |` followed by `| --- | --- |`).
        if trimmed.contains('|')
            && i + 1 < lines.len()
            && is_markdown_table_divider(lines[i + 1].trim())
        {
            let headers = split_table_cells(trimmed)
                .into_iter()
                .map(|c| parse_inline_markdown(&c))
                .collect();
            let alignments = parse_table_alignments(lines[i + 1].trim());
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_line = lines[i].trim();
                if row_line.is_empty() || !row_line.contains('|') {
                    break;
                }
                rows.push(
                    split_table_cells(row_line)
                        .into_iter()
                        .map(|c| parse_inline_markdown(&c))
                        .collect(),
                );
                i += 1;
            }
            blocks.push(Block::Table {
                headers,
                alignments,
                rows,
            });
            continue;
        }

        // Unordered / Task / Ordered list.
        if let Some((ordered, start_num, _, _)) = parse_list_line(trimmed) {
            let mut items = Vec::new();
            while i < lines.len() {
                let cur = lines[i].trim();
                let Some((cur_ord, _, checked, item_text)) = parse_list_line(cur) else {
                    break;
                };
                if cur_ord != ordered {
                    break;
                }
                items.push(ListItem {
                    checked,
                    blocks: vec![Block::Paragraph(parse_inline_markdown(item_text))],
                });
                i += 1;
            }
            blocks.push(Block::List {
                ordered,
                start: start_num,
                items,
            });
            continue;
        }

        // Standalone Markdown figure (`![alt](src)` with optional italicized caption next line).
        if let Some((alt, src)) = parse_standalone_markdown_image(trimmed) {
            i += 1;
            let caption = if i < lines.len() {
                let next = lines[i].trim();
                if let Some(inner) = next
                    .strip_prefix('*')
                    .and_then(|s| s.strip_suffix('*'))
                    .filter(|s| !s.is_empty() && !s.starts_with('*'))
                {
                    i += 1;
                    Some(parse_inline_markdown(inner))
                } else {
                    None
                }
            } else {
                None
            };
            blocks.push(Block::Figure {
                src,
                alt,
                title: None,
                caption,
            });
            continue;
        }

        // Paragraph (accumulates contiguous non-block lines).
        let mut para_lines = Vec::new();
        while i < lines.len() {
            let cur = lines[i].trim();
            if cur.is_empty()
                || cur.starts_with('#')
                || cur.starts_with("```")
                || cur.starts_with("~~~")
                || cur.starts_with('>')
                || cur.starts_with("$$")
                || parse_list_line(cur).is_some()
            {
                break;
            }
            para_lines.push(cur);
            i += 1;
        }
        if !para_lines.is_empty() {
            blocks.push(Block::Paragraph(parse_inline_markdown(
                &para_lines.join(" "),
            )));
        }
    }

    blocks
}

fn parse_standalone_markdown_image(trimmed: &str) -> Option<(String, String)> {
    let rest = trimmed.strip_prefix("![")?;
    let close_bracket = rest.find("](")?;
    let after_open = &rest[close_bracket + 2..];
    let close_paren = after_open.find(')')?;
    if close_paren + 1 != after_open.len() {
        return None;
    }
    let alt = rest[..close_bracket].trim().to_owned();
    let src = after_open[..close_paren].trim().to_owned();
    (!src.is_empty()).then_some((alt, src))
}

fn parse_gfm_alert_tag(line: &str) -> Option<AlertKind> {
    match line {
        "[!NOTE]" => Some(AlertKind::Note),
        "[!TIP]" => Some(AlertKind::Tip),
        "[!IMPORTANT]" => Some(AlertKind::Important),
        "[!WARNING]" => Some(AlertKind::Warning),
        "[!CAUTION]" => Some(AlertKind::Caution),
        _ => None,
    }
}

fn parse_list_line(trimmed: &str) -> Option<(bool, u64, Option<bool>, &str)> {
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = trimmed.strip_prefix(bullet) {
            if let Some(task) = rest
                .strip_prefix("[x] ")
                .or_else(|| rest.strip_prefix("[X] "))
            {
                return Some((false, 1, Some(true), task));
            }
            if let Some(task) = rest.strip_prefix("[ ] ") {
                return Some((false, 1, Some(false), task));
            }
            return Some((false, 1, None, rest));
        }
    }
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len > 0
        && let Some(after_digits) = trimmed.get(digits_len..)
        && let Some(rest) = after_digits.strip_prefix(". ")
        && let Ok(num) = trimmed[..digits_len].parse::<u64>()
    {
        return Some((true, num, None, rest));
    }
    None
}

fn is_markdown_table_divider(line: &str) -> bool {
    if !line.contains('-') {
        return false;
    }
    let cells = split_table_cells(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty() && t.chars().all(|ch| matches!(ch, '-' | ':'))
        })
}

fn split_table_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim().trim_start_matches('|').trim_end_matches('|');
    trimmed
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

fn parse_table_alignments(line: &str) -> Vec<TableAlign> {
    split_table_cells(line)
        .into_iter()
        .map(|cell| {
            let left = cell.starts_with(':');
            let right = cell.ends_with(':');
            match (left, right) {
                (true, true) => TableAlign::Center,
                (true, false) => TableAlign::Left,
                (false, true) => TableAlign::Right,
                (false, false) => TableAlign::None,
            }
        })
        .collect()
}

/// Parse common inline GFM formatting (`code`, `**strong**`, `*em*`, `~~strike~~`, `[link](url)`).
#[must_use]
pub fn parse_inline_markdown(text: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut rest = text;
    let mut plain = String::new();

    let flush_plain = |buf: &mut String, dst: &mut Vec<Inline>| {
        if !buf.is_empty() {
            dst.push(Inline::Text(std::mem::take(buf)));
        }
    };

    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('`')
            && let Some(end) = after.find('`')
        {
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Code(after[..end].to_owned()));
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("**")
            && let Some(end) = after.find("**")
            && end > 0
        {
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Strong(parse_inline_markdown(&after[..end])));
            rest = &after[end + 2..];
            continue;
        }
        if let Some(after) = rest.strip_prefix("~~")
            && let Some(end) = after.find("~~")
            && end > 0
        {
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Strikethrough(parse_inline_markdown(&after[..end])));
            rest = &after[end + 2..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('*')
            && !after.starts_with('*')
            && let Some(end) = after.find('*')
            && end > 0
        {
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Emphasis(parse_inline_markdown(&after[..end])));
            rest = &after[end + 1..];
            continue;
        }
        if let Some(after) = rest.strip_prefix('[')
            && let Some(close_bracket) = after.find("](")
            && let Some(close_paren) = after[close_bracket + 2..].find(')')
        {
            let label = &after[..close_bracket];
            let href = &after[close_bracket + 2..close_bracket + 2 + close_paren];
            flush_plain(&mut plain, &mut out);
            out.push(Inline::Link {
                href: href.to_owned(),
                title: None,
                content: parse_inline_markdown(label),
            });
            rest = &after[close_bracket + 2 + close_paren + 1..];
            continue;
        }
        let ch = rest.chars().next().unwrap();
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    flush_plain(&mut plain, &mut out);
    if out.is_empty() {
        out.push(Inline::Text(String::new()));
    }
    out
}

/// Flatten typed inline AST nodes into clean readable plain text (used for headings/TOC/stats).
#[must_use]
pub fn inlines_to_plain_text(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(t) | Inline::Code(t) | Inline::MathInline(t) => out.push_str(t),
            Inline::Emphasis(inner)
            | Inline::Strong(inner)
            | Inline::Strikethrough(inner)
            | Inline::Link { content: inner, .. } => {
                out.push_str(&inlines_to_plain_text(inner));
            }
            Inline::Image { alt, .. } => {
                if !alt.is_empty() {
                    out.push_str(alt);
                }
            }
            Inline::FootnoteRef(id) => {
                out.push('[');
                out.push_str(id);
                out.push(']');
            }
            Inline::SoftBreak => out.push(' '),
            Inline::HardBreak => out.push('\n'),
        }
    }
    out
}

fn collect_block_stats(
    block: &Block,
    headings: &mut Vec<HeadingOutlineEntry>,
    word_count: &mut usize,
) {
    match block {
        Block::Heading { level, id, content } => {
            let text = inlines_to_plain_text(content);
            *word_count += text.split_whitespace().count();
            headings.push(HeadingOutlineEntry {
                level: *level,
                text,
                id: id.clone(),
            });
        }
        Block::Paragraph(inlines) => {
            *word_count += inlines_to_plain_text(inlines).split_whitespace().count();
        }
        Block::CodeBlock { code, .. } => {
            *word_count += code.split_whitespace().count();
        }
        Block::BlockQuote(inner) | Block::Alert { blocks: inner, .. } => {
            for b in inner {
                collect_block_stats(b, headings, word_count);
            }
        }
        Block::List { items, .. } => {
            for item in items {
                for b in &item.blocks {
                    collect_block_stats(b, headings, word_count);
                }
            }
        }
        Block::Table { headers, rows, .. } => {
            for h in headers {
                *word_count += inlines_to_plain_text(h).split_whitespace().count();
            }
            for r in rows {
                for c in r {
                    *word_count += inlines_to_plain_text(c).split_whitespace().count();
                }
            }
        }
        Block::MathBlock { tex } => {
            *word_count += tex.split_whitespace().count();
        }
        Block::Figure { alt, caption, .. } => {
            *word_count += alt.split_whitespace().count();
            if let Some(cap) = caption {
                *word_count += inlines_to_plain_text(cap).split_whitespace().count();
            }
        }
        Block::DefinitionList(items) => {
            for item in items {
                *word_count += inlines_to_plain_text(&item.term).split_whitespace().count();
                for def in &item.definitions {
                    for b in def {
                        collect_block_stats(b, headings, word_count);
                    }
                }
            }
        }
        Block::ThematicBreak | Block::OmittedFrameNotice { .. } => {}
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ---------------------------------------------------------------------------
// Native GPUI DocumentAst Renderer (shared by Reader Mode & Maximized Note preview)
// ---------------------------------------------------------------------------

type LinkClickHandler = Rc<dyn Fn(String, &mut Window, &mut App)>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct HeaderPresentation {
    title: Option<String>,
    kickers: Vec<String>,
    skipped_h1_block: Option<usize>,
    skipped_kicker_blocks: std::collections::BTreeSet<usize>,
}

fn normalize_title_for_match(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn titles_match_normalized(meta_title: &str, h1_text: &str) -> bool {
    let meta = normalize_title_for_match(meta_title);
    let h1 = normalize_title_for_match(h1_text);
    if meta.is_empty() || h1.is_empty() {
        return false;
    }
    if meta == h1 {
        return true;
    }
    for sep in [" · ", " - ", " | ", " — ", " – ", " : "] {
        if let Some(rest) = meta.strip_prefix(&h1)
            && rest.starts_with(sep)
        {
            return true;
        }
        if let Some(rest) = h1.strip_prefix(&meta)
            && rest.starts_with(sep)
        {
            return true;
        }
    }
    false
}

/// Search the first 3 blocks for an H1 matching `meta.title` (normalized) so the
/// Reader header never duplicates the article H1, lifting any preceding kicker
/// paragraph(s) into a quiet eyebrow above the title.
fn extract_header_presentation(doc: &DocumentAst) -> HeaderPresentation {
    let meta_title = doc
        .metadata
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let search_limit = doc.blocks.len().min(3);
    for (idx, block) in doc.blocks.iter().take(search_limit).enumerate() {
        if let Block::Heading {
            level: 1, content, ..
        } = block
        {
            let h1_text = inlines_to_plain_text(content).trim().to_owned();
            if h1_text.is_empty() {
                continue;
            }
            let matches = match meta_title {
                Some(mt) => titles_match_normalized(mt, &h1_text),
                None => true,
            };
            if matches {
                let mut kickers = Vec::new();
                let mut skipped_kicker_blocks = std::collections::BTreeSet::new();
                for (k_idx, prev) in doc.blocks.iter().take(idx).enumerate() {
                    if let Block::Paragraph(inlines) = prev {
                        let text = inlines_to_plain_text(inlines).trim().to_owned();
                        if !text.is_empty() && text.len() <= 160 {
                            kickers.push(text);
                            skipped_kicker_blocks.insert(k_idx);
                        }
                    }
                }
                return HeaderPresentation {
                    title: Some(h1_text),
                    kickers,
                    skipped_h1_block: Some(idx),
                    skipped_kicker_blocks,
                };
            }
        }
    }

    HeaderPresentation {
        title: meta_title.map(str::to_owned),
        kickers: Vec::new(),
        skipped_h1_block: None,
        skipped_kicker_blocks: std::collections::BTreeSet::new(),
    }
}

/// Format clean editorial meta for the Reader eyebrow (`Site · N min read`).
#[must_use]
fn format_reader_eyebrow(meta: &DocumentMetadata, report: &ExtractionReport) -> String {
    let mut parts = Vec::new();
    if let Some(site) = meta
        .site
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(site.to_owned());
    } else if let Some(url) = meta.url.as_deref() {
        let host = host_from_url(url);
        if !host.is_empty() {
            parts.push(host);
        }
    }
    if let Some(author) = meta
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(author.to_owned());
    }
    if let Some(published) = meta
        .published
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(published.to_owned());
    }
    parts.push(format!("{} min read", report.reading_time_min.max(1)));
    parts.join(" · ")
}

#[derive(Clone, Copy, Debug, Default)]
struct ActiveInlineFlags {
    bold: bool,
    italic: bool,
    strike: bool,
    link: bool,
}

#[derive(Debug, Default)]
struct FlattenedInlines {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    font_overrides: Vec<(Range<usize>, SharedString)>,
    links: Vec<(Range<usize>, String)>,
}

fn build_highlight_style(flags: ActiveInlineFlags, theme: &Theme) -> Option<HighlightStyle> {
    if !flags.bold && !flags.italic && !flags.strike && !flags.link {
        return None;
    }
    let mut style = HighlightStyle::default();
    if flags.bold {
        style.font_weight = Some(FontWeight::BOLD);
    }
    if flags.italic {
        // Keep italic prose in `foreground` (never dimmed to `secondary`).
        style.font_style = Some(FontStyle::Italic);
    }
    if flags.strike {
        style.color = Some(rgb(theme.muted).into());
        style.strikethrough = Some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(rgb(theme.muted).into()),
        });
    }
    if flags.link {
        style.color = Some(rgb(theme.accent).into());
        style.underline = Some(UnderlineStyle {
            thickness: px(1.),
            color: Some(rgb(theme.accent).into()),
            wavy: false,
        });
    }
    Some(style)
}

fn flatten_inlines_into(
    inlines: &[Inline],
    flags: ActiveInlineFlags,
    theme: &Theme,
    out: &mut FlattenedInlines,
) {
    for inline in inlines {
        match inline {
            Inline::Text(text) => {
                if text.is_empty() {
                    continue;
                }
                let start = out.text.len();
                out.text.push_str(text);
                let end = out.text.len();
                if let Some(style) = build_highlight_style(flags, theme) {
                    out.highlights.push((start..end, style));
                }
            }
            Inline::Code(code) => {
                if code.is_empty() {
                    continue;
                }
                let start = out.text.len();
                out.text.push_str(code);
                let end = out.text.len();
                let mut style = build_highlight_style(flags, theme).unwrap_or_default();
                if !flags.link {
                    style.color = Some(rgb(theme.accent).into());
                }
                style.background_color = Some(rgb(theme.field).into());
                out.highlights.push((start..end, style));
                out.font_overrides
                    .push((start..end, theme.font_mono.clone()));
            }
            Inline::Strong(inner) => {
                let mut next = flags;
                next.bold = true;
                flatten_inlines_into(inner, next, theme, out);
            }
            Inline::Emphasis(inner) => {
                let mut next = flags;
                next.italic = true;
                flatten_inlines_into(inner, next, theme, out);
            }
            Inline::Strikethrough(inner) => {
                let mut next = flags;
                next.strike = true;
                flatten_inlines_into(inner, next, theme, out);
            }
            Inline::Link { href, content, .. } => {
                let mut next = flags;
                next.link = true;
                let start = out.text.len();
                if inlines_to_plain_text(content).trim().is_empty() {
                    out.text.push_str(href);
                    let end = out.text.len();
                    if end > start
                        && let Some(style) = build_highlight_style(next, theme)
                    {
                        out.highlights.push((start..end, style));
                    }
                } else {
                    flatten_inlines_into(content, next, theme, out);
                }
                let end = out.text.len();
                if end > start && !href.trim().is_empty() {
                    out.links.push((start..end, href.clone()));
                }
            }
            Inline::Image { alt, src, .. } => {
                let label = if alt.is_empty() {
                    format!("[Image: {src}]")
                } else {
                    format!("[Image: {alt}]")
                };
                let start = out.text.len();
                out.text.push_str(&label);
                let end = out.text.len();
                let mut style = build_highlight_style(flags, theme).unwrap_or_default();
                style.color = Some(rgb(theme.muted).into());
                out.highlights.push((start..end, style));
            }
            Inline::MathInline(tex) => {
                if tex.is_empty() {
                    continue;
                }
                let start = out.text.len();
                out.text.push_str(tex);
                let end = out.text.len();
                let mut style = build_highlight_style(flags, theme).unwrap_or_default();
                style.color = Some(rgb(theme.warning).into());
                style.background_color = Some(rgb(theme.field).into());
                out.highlights.push((start..end, style));
                out.font_overrides
                    .push((start..end, theme.font_mono.clone()));
            }
            Inline::FootnoteRef(id) => {
                let label = format!("[{id}]");
                let start = out.text.len();
                out.text.push_str(&label);
                let end = out.text.len();
                let mut style = build_highlight_style(flags, theme).unwrap_or_default();
                style.color = Some(rgb(theme.accent).into());
                out.highlights.push((start..end, style));
            }
            Inline::SoftBreak => out.text.push(' '),
            Inline::HardBreak => out.text.push('\n'),
        }
    }
}

fn flatten_inlines(inlines: &[Inline], theme: &Theme) -> FlattenedInlines {
    let mut out = FlattenedInlines::default();
    flatten_inlines_into(inlines, ActiveInlineFlags::default(), theme, &mut out);
    out
}

/// Render all blocks (and footnotes) of an [`omasium_extract::DocumentAst`] natively in GPUI.
pub fn render_document_ast_blocks(
    doc: &DocumentAst,
    base_font_size: f32,
    selected_heading: Option<usize>,
    theme: &Theme,
) -> Vec<AnyElement> {
    let mut ctx = BlockRenderContext {
        heading_cursor: 0,
        inline_id: 0,
        selected_heading,
        on_link_click: None,
        theme,
    };
    let mut elements = Vec::with_capacity(doc.blocks.len() + 1);
    for block in &doc.blocks {
        elements.push(render_block(block, base_font_size, &mut ctx));
    }
    if let Some(footnotes) = render_footnotes(doc, base_font_size, &mut ctx) {
        elements.push(footnotes);
    }
    elements
}

struct BlockRenderContext<'a> {
    heading_cursor: usize,
    inline_id: usize,
    selected_heading: Option<usize>,
    on_link_click: Option<LinkClickHandler>,
    theme: &'a Theme,
}

fn render_footnotes(
    doc: &DocumentAst,
    base_font_size: f32,
    ctx: &mut BlockRenderContext<'_>,
) -> Option<AnyElement> {
    if doc.footnotes.is_empty() {
        return None;
    }
    let fn_size = (base_font_size - 2.0).max(11.);
    Some(
        div()
            .mt(px(24.))
            .pt(px(14.))
            .border_t_1()
            .border_color(rgb(ctx.theme.hairline))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px((base_font_size - 3.0).max(11.)))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(ctx.theme.muted))
                    .child("Footnotes"),
            )
            .children(doc.footnotes.iter().map(|fn_def| {
                let saved_cursor = ctx.heading_cursor;
                ctx.heading_cursor = usize::MAX;
                let children: Vec<AnyElement> = fn_def
                    .blocks
                    .iter()
                    .map(|b| render_block(b, fn_size, ctx))
                    .collect();
                ctx.heading_cursor = saved_cursor;
                div()
                    .flex()
                    .gap(px(8.))
                    .text_size(px(fn_size))
                    .text_color(rgb(ctx.theme.muted))
                    .child(
                        div()
                            .flex_none()
                            .font_family(ctx.theme.font_mono.clone())
                            .child(format!("[{}]", fn_def.id)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(children),
                    )
            }))
            .into_any_element(),
    )
}

fn render_inlines(
    inlines: &[Inline],
    font_size: f32,
    line_height_px: f32,
    base_color: u32,
    ctx: &mut BlockRenderContext<'_>,
) -> AnyElement {
    let flat = flatten_inlines(inlines, ctx.theme);
    let mut styled = StyledText::new(flat.text);
    if !flat.highlights.is_empty() {
        styled = styled.with_highlights(flat.highlights);
    }
    if !flat.font_overrides.is_empty() {
        styled = styled.with_font_family_overrides(flat.font_overrides);
    }

    let text_el: AnyElement = if !flat.links.is_empty()
        && let Some(handler) = ctx.on_link_click.clone()
    {
        let elem_idx = ctx.inline_id;
        ctx.inline_id = ctx.inline_id.saturating_add(1);
        let ranges: Vec<Range<usize>> = flat.links.iter().map(|(r, _)| r.clone()).collect();
        let hrefs: Vec<String> = flat.links.into_iter().map(|(_, href)| href).collect();
        InteractiveText::new(("reader-inline-text", elem_idx), styled)
            .on_click(ranges, move |range_ix, window, cx| {
                if let Some(href) = hrefs.get(range_ix) {
                    handler(href.clone(), window, cx);
                }
            })
            .into_any_element()
    } else {
        styled.into_any_element()
    };

    div()
        .w_full()
        .text_size(px(font_size))
        .line_height(px(line_height_px))
        .text_color(rgb(base_color))
        .child(text_el)
        .into_any_element()
}

fn render_block(block: &Block, font_size: f32, ctx: &mut BlockRenderContext<'_>) -> AnyElement {
    let theme = ctx.theme;
    let body_lh = (font_size * 1.6).round();

    match block {
        Block::Heading { level, content, .. } => {
            let idx = ctx.heading_cursor;
            ctx.heading_cursor = ctx.heading_cursor.saturating_add(1);
            let is_selected = ctx.selected_heading == Some(idx);
            let (h_size, h_lh, mt_px, mb_px) = match level {
                1 => (
                    (font_size * 1.75).round(),
                    (font_size * 1.75 * 1.2).round(),
                    (font_size * 2.25).round(),
                    (font_size * 0.5).round(),
                ),
                2 => (
                    (font_size * 1.5).round(),
                    (font_size * 1.5 * 1.25).round(),
                    (font_size * 2.25).round(),
                    (font_size * 0.5).round(),
                ),
                3 => (
                    (font_size * 1.2).round(),
                    (font_size * 1.2 * 1.3).round(),
                    (font_size * 1.75).round(),
                    (font_size * 0.4).round(),
                ),
                _ => (
                    (font_size * 1.05).round(),
                    (font_size * 1.05 * 1.35).round(),
                    (font_size * 1.25).round(),
                    (font_size * 0.35).round(),
                ),
            };
            div()
                .relative()
                .mt(px(mt_px))
                .mb(px(mb_px))
                .when(is_selected, |el| {
                    // Subtle margin marker outside text column so heading text never shifts horizontally.
                    el.child(
                        div()
                            .absolute()
                            .left(px(-12.))
                            .top(px(3.))
                            .bottom(px(3.))
                            .w(px(2.))
                            .rounded(px(1.))
                            .bg(rgb(theme.accent)),
                    )
                })
                .text_size(px(h_size))
                .line_height(px(h_lh))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme.foreground))
                .child(inlines_to_plain_text(content))
                .into_any_element()
        }
        Block::Paragraph(inlines) => div()
            .mb(px(font_size))
            .child(render_inlines(
                inlines,
                font_size,
                body_lh,
                theme.foreground,
                ctx,
            ))
            .into_any_element(),
        Block::CodeBlock { language, code } => {
            let code_size = (font_size - 2.0).max(11.);
            let code_lh = (code_size * 1.5).round();
            div()
                .my(px(font_size))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .overflow_hidden()
                .flex()
                .flex_col()
                .when_some(language.clone(), |el, lang| {
                    el.child(
                        div()
                            .px(px(12.))
                            .py(px(5.))
                            .border_b_1()
                            .border_color(rgb(theme.hairline))
                            .text_size(px(theme.text_meta()))
                            .font_family(theme.font_mono.clone())
                            .text_color(rgb(theme.muted))
                            .child(lang),
                    )
                })
                .child(
                    div()
                        .p(px(12.))
                        .font_family(theme.font_mono.clone())
                        .text_size(px(code_size))
                        .line_height(px(code_lh))
                        .text_color(rgb(theme.foreground))
                        .child(code.clone()),
                )
                .into_any_element()
        }
        Block::BlockQuote(inner) => {
            let children: Vec<AnyElement> = inner
                .iter()
                .map(|b| render_block(b, font_size, ctx))
                .collect();
            div()
                .my(px(font_size))
                .pl(px(16.))
                .border_l_2()
                .border_color(rgb(theme.border))
                .text_color(rgb(theme.secondary))
                .flex()
                .flex_col()
                .children(children)
                .into_any_element()
        }
        Block::Alert { kind, blocks } => {
            let accent_color = match kind {
                AlertKind::Note => theme.info,
                AlertKind::Tip => theme.success,
                AlertKind::Important => theme.ansi[5],
                AlertKind::Warning => theme.warning,
                AlertKind::Caution => theme.danger,
            };
            let children: Vec<AnyElement> = blocks
                .iter()
                .map(|b| render_block(b, font_size, ctx))
                .collect();
            div()
                .relative()
                .overflow_hidden()
                .my(px(font_size))
                .pl(px(15.))
                .pr(px(12.))
                .py(px(10.))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(3.))
                        .bg(rgb(accent_color)),
                )
                .child(
                    div()
                        .text_size(px(theme.text_meta()))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(accent_color))
                        .child(kind.gfm_tag()),
                )
                .children(children)
                .into_any_element()
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            let rendered_items: Vec<AnyElement> = items
                .iter()
                .enumerate()
                .map(|(idx, item)| {
                    let marker = match item.checked {
                        Some(true) => "☑".to_owned(),
                        Some(false) => "☐".to_owned(),
                        None if *ordered => format!("{}.", start + idx as u64),
                        None => "•".to_owned(),
                    };
                    let item_blocks: Vec<AnyElement> = item
                        .blocks
                        .iter()
                        .map(|b| match b {
                            Block::Paragraph(inlines) => {
                                render_inlines(inlines, font_size, body_lh, theme.foreground, ctx)
                            }
                            other => render_block(other, font_size, ctx),
                        })
                        .collect();
                    div()
                        .flex()
                        .items_start()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_none()
                                .min_w(px(18.))
                                .text_size(px(font_size))
                                .line_height(px(body_lh))
                                .text_color(rgb(theme.muted))
                                .child(marker),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .children(item_blocks),
                        )
                        .into_any_element()
                })
                .collect();
            div()
                .mb(px(font_size))
                .pl(px(8.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .children(rendered_items)
                .into_any_element()
        }
        Block::Table {
            headers,
            alignments,
            rows,
        } => {
            let cell_size = (font_size - 1.5).max(11.);
            let cell_lh = (cell_size * 1.45).round();
            let align_cell = |col_idx: usize| -> gpui::Div {
                let mut cell = div().flex_1().min_w_0().px(px(10.)).py(px(6.));
                if let Some(TableAlign::Right) = alignments.get(col_idx) {
                    cell = cell.flex().justify_end();
                } else if let Some(TableAlign::Center) = alignments.get(col_idx) {
                    cell = cell.flex().justify_center();
                }
                cell
            };
            let header_row = (!headers.is_empty()).then(|| {
                let cells: Vec<AnyElement> = headers
                    .iter()
                    .enumerate()
                    .map(|(c_idx, h)| {
                        align_cell(c_idx)
                            .child(render_inlines(h, cell_size, cell_lh, theme.foreground, ctx))
                            .into_any_element()
                    })
                    .collect();
                div()
                    .flex()
                    .bg(rgb(theme.field))
                    .border_b_1()
                    .border_color(rgb(theme.hairline))
                    .font_weight(FontWeight::SEMIBOLD)
                    .children(cells)
            });
            let body_rows: Vec<AnyElement> = rows
                .iter()
                .enumerate()
                .map(|(r_idx, row)| {
                    let cells: Vec<AnyElement> = row
                        .iter()
                        .enumerate()
                        .map(|(c_idx, cell)| {
                            align_cell(c_idx)
                                .child(render_inlines(
                                    cell,
                                    cell_size,
                                    cell_lh,
                                    theme.foreground,
                                    ctx,
                                ))
                                .into_any_element()
                        })
                        .collect();
                    div()
                        .flex()
                        .when(r_idx > 0, |el| {
                            el.border_t_1().border_color(rgb(theme.hairline))
                        })
                        .children(cells)
                        .into_any_element()
                })
                .collect();
            div()
                .my(px(font_size))
                .rounded(px(6.))
                .border_1()
                .border_color(rgb(theme.hairline))
                .overflow_hidden()
                .flex()
                .flex_col()
                .when_some(header_row, |tbl, hdr| tbl.child(hdr))
                .children(body_rows)
                .into_any_element()
        }
        Block::MathBlock { tex } => {
            let math_size = (font_size - 1.0).max(12.);
            div()
                .my(px(font_size))
                .p(px(12.))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.hairline))
                .font_family(theme.font_mono.clone())
                .text_size(px(math_size))
                .line_height(px((math_size * 1.45).round()))
                .text_color(rgb(theme.warning))
                .child(tex.clone())
                .into_any_element()
        }
        Block::Figure {
            src,
            alt,
            title,
            caption,
        } => {
            let cap_size = (font_size - 2.0).max(12.);
            let cap_lh = (cap_size * 1.45).round();
            let image_label = if !alt.trim().is_empty() {
                alt.trim().to_owned()
            } else {
                src.rsplit('/').next().unwrap_or(src).to_owned()
            };
            let caption_el: Option<AnyElement> = if let Some(cap_inlines) = caption
                && !inlines_to_plain_text(cap_inlines).trim().is_empty()
            {
                Some(render_inlines(
                    cap_inlines,
                    cap_size,
                    cap_lh,
                    theme.muted,
                    ctx,
                ))
            } else if let Some(t) = title.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && t != alt.trim()
            {
                Some(
                    div()
                        .text_size(px(cap_size))
                        .line_height(px(cap_lh))
                        .text_color(rgb(theme.muted))
                        .child(t.to_owned())
                        .into_any_element(),
                )
            } else {
                None
            };
            div()
                .my(px((font_size * 1.25).round()))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .px(px(14.))
                        .py(px(12.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(13.))
                                .text_color(rgb(theme.muted))
                                .child("▭"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(theme.text_meta()))
                                .line_height(px((theme.text_meta() * 1.45).round()))
                                .text_color(rgb(theme.muted))
                                .child(image_label),
                        ),
                )
                .when_some(caption_el, |fig, cap| fig.child(cap))
                .into_any_element()
        }
        Block::DefinitionList(items) => {
            let rendered: Vec<AnyElement> = items
                .iter()
                .map(|item| {
                    let defs: Vec<AnyElement> = item
                        .definitions
                        .iter()
                        .map(|def| {
                            let children: Vec<AnyElement> = def
                                .iter()
                                .map(|b| render_block(b, font_size, ctx))
                                .collect();
                            div()
                                .pl(px(16.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .children(children)
                                .into_any_element()
                        })
                        .collect();
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(font_size))
                                .line_height(px(body_lh))
                                .child(inlines_to_plain_text(&item.term)),
                        )
                        .children(defs)
                        .into_any_element()
                })
                .collect();
            div()
                .mb(px(font_size))
                .flex()
                .flex_col()
                .gap(px(8.))
                .children(rendered)
                .into_any_element()
        }
        Block::ThematicBreak => div()
            .my(px((font_size * 1.5).round()))
            .h(px(1.))
            .w_full()
            .bg(rgb(theme.hairline))
            .into_any_element(),
        Block::OmittedFrameNotice { origin, src } => div()
            .my(px(font_size))
            .px(px(12.))
            .py(px(8.))
            .rounded(px(5.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.hairline))
            .text_size(px(theme.text_meta()))
            .text_color(rgb(theme.muted))
            .child(format!("Cross-origin frame omitted: {origin} ({src})"))
            .into_any_element(),
    }
}

#[derive(IntoElement)]
struct ReaderOutlineButton {
    shell: Entity<Shell>,
    theme: Theme,
}

impl RenderOnce for ReaderOutlineButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let outline_open = {
            let shell = self.shell.read(cx);
            shell.right_panel.open && shell.right_panel.active_tab == PanelTab::About
        };
        let shell_weak = self.shell.downgrade();
        let theme = self.theme;
        div()
            .id("reader-outline-btn")
            .role(Role::Button)
            .aria_label("Outline")
            .cursor_pointer()
            .px(px(6.))
            .py(px(2.))
            .rounded(px(4.))
            .text_size(px(theme.text_meta()))
            .when(outline_open, |el| {
                el.bg(rgb(theme.wash))
                    .text_color(rgb(theme.accent))
                    .font_weight(FontWeight::MEDIUM)
            })
            .when(!outline_open, |el| {
                el.text_color(rgb(theme.muted))
                    .hover(|s| s.text_color(rgb(theme.foreground)))
            })
            .tooltip(keybind_tooltip(
                "Toggle outline",
                Some("Ctrl Alt B"),
                &theme,
            ))
            .on_click(move |_, window, cx| {
                let _ = shell_weak.update(cx, |shell, cx| {
                    if shell.right_panel.open && shell.right_panel.active_tab == PanelTab::About {
                        shell.close_right_panel(window, cx);
                    } else {
                        shell.open_right_panel_tab(PanelTab::About, window, cx);
                    }
                });
            })
            .child("Outline")
    }
}

/// Render the full Native GPUI Reader Mode viewport (Reader strip + Rendered AST or Raw Markdown).
pub fn render_reader_viewport(
    state: &ReaderTabState,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    let meta = &state.result.document.metadata;
    let report = &state.result.report;
    let s = state.font_size;
    let column_max_w = (state.measure_ch as f32 * s * 0.58).clamp(480.0, 960.0);
    let prose_font = match state.font_family {
        ReaderFontFamily::Sans => theme.font_sans.clone(),
        ReaderFontFamily::Serif => theme.font_serif.clone(),
    };

    let scroll_y = (-f32::from(state.scroll_handle.offset().y)).max(0.0);
    let max_y = f32::from(state.scroll_handle.max_offset().y).max(0.0);
    let reading_progress = if max_y > 1.0 {
        (scroll_y / max_y).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let view_pill =
        |id: &'static str,
         label: &'static str,
         shortcut: Option<&'static str>,
         active: bool,
         on_click: fn(&mut Shell, &mut Window, &mut Context<Shell>)| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .cursor_pointer()
                .px(px(8.))
                .py(px(2.))
                .rounded(px(3.))
                .text_size(px(theme.text_meta()))
                .when(active, |el| {
                    el.bg(rgb(theme.selection))
                        .text_color(rgb(theme.foreground))
                        .font_weight(FontWeight::MEDIUM)
                })
                .when(!active, |el| {
                    el.text_color(rgb(theme.muted))
                        .hover(|st| st.text_color(rgb(theme.foreground)))
                })
                .tooltip(keybind_tooltip(label, shortcut, theme))
                .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
                .child(label)
        };

    let text_tab = |id: &'static str,
                    label: &'static str,
                    tip_label: &'static str,
                    shortcut: Option<&'static str>,
                    active: bool,
                    on_click: fn(&mut Shell, &mut Window, &mut Context<Shell>)| {
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(label)
            .cursor_pointer()
            .px(px(4.))
            .py(px(2.))
            .rounded(px(3.))
            .text_size(px(theme.text_meta()))
            .text_color(rgb(if active {
                theme.foreground
            } else {
                theme.muted
            }))
            .when(active, |el| el.font_weight(FontWeight::MEDIUM))
            .hover(|st| st.text_color(rgb(theme.foreground)))
            .tooltip(keybind_tooltip(tip_label, shortcut, theme))
            .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
            .child(label)
    };

    let reader_strip = div()
        .id("reader-strip")
        .relative()
        .flex_none()
        .w_full()
        .h(px(34.))
        .px(px(12.))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(theme.hairline))
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                // Sole joined pill group: Reader | Markdown | Live page
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(1.))
                        .p(px(2.))
                        .rounded(px(5.))
                        .bg(rgb(theme.background))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .child(view_pill(
                            "reader-view-rendered",
                            "Reader",
                            Some("Ctrl Alt M"),
                            state.view_mode == ReaderViewMode::Rendered,
                            |this, _, cx| this.set_reader_view_mode(ReaderViewMode::Rendered, cx),
                        ))
                        .child(view_pill(
                            "reader-view-markdown",
                            "Markdown",
                            Some("Ctrl Alt M"),
                            state.view_mode == ReaderViewMode::RawMarkdown,
                            |this, _, cx| {
                                this.set_reader_view_mode(ReaderViewMode::RawMarkdown, cx)
                            },
                        ))
                        .child(view_pill(
                            "reader-view-live",
                            "Live page",
                            Some("Ctrl Alt R"),
                            false,
                            |this, window, cx| this.exit_reader_mode(window, cx),
                        )),
                )
                .child(div().w(px(1.)).h(px(14.)).bg(rgb(theme.hairline)))
                // Text-only extraction mode tabs: Article · Full
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .child(text_tab(
                            "reader-mode-article",
                            "Article",
                            "Article extraction",
                            None,
                            state.extract_mode == ExtractMode::Article,
                            |this, _, cx| this.set_reader_extract_mode(ExtractMode::Article, cx),
                        ))
                        .child(
                            div()
                                .text_size(px(theme.text_meta()))
                                .text_color(rgb(theme.muted))
                                .child("·"),
                        )
                        .child(text_tab(
                            "reader-mode-full",
                            "Full",
                            "Full document extraction",
                            None,
                            state.extract_mode == ExtractMode::Full,
                            |this, _, cx| this.set_reader_extract_mode(ExtractMode::Full, cx),
                        )),
                ),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                // Type stepper: A− 16 A+ + Sans/Serif
                .child(text_tab(
                    "reader-font-dec",
                    "A\u{2212}",
                    "Decrease font size",
                    None,
                    false,
                    |this, _, cx| this.adjust_reader_font_size(-1.0, cx),
                ))
                .child(
                    div()
                        .font_family(theme.font_mono.clone())
                        .text_size(px(theme.text_meta()))
                        .text_color(rgb(theme.muted))
                        .child(format!("{:.0}", s)),
                )
                .child(text_tab(
                    "reader-font-inc",
                    "A+",
                    "Increase font size",
                    None,
                    false,
                    |this, _, cx| this.adjust_reader_font_size(1.0, cx),
                ))
                .child(text_tab(
                    "reader-font-family",
                    match state.font_family {
                        ReaderFontFamily::Sans => "Sans",
                        ReaderFontFamily::Serif => "Serif",
                    },
                    "Toggle Sans / Serif font",
                    None,
                    false,
                    |this, _, cx| this.toggle_reader_font_family(cx),
                ))
                .child(
                    div()
                        .w(px(1.))
                        .h(px(14.))
                        .mx(px(2.))
                        .bg(rgb(theme.hairline)),
                )
                .child(text_tab(
                    "reader-copy-md",
                    "Copy Markdown",
                    "Copy as Markdown",
                    Some("Ctrl ⇧ M"),
                    false,
                    |this, _, cx| this.copy_active_markdown(cx),
                ))
                .child(text_tab(
                    "reader-save-rl",
                    "Save to Reading List",
                    "Save to Reading List",
                    Some("Ctrl Alt D"),
                    false,
                    |this, window, cx| this.save_active_to_reading_list(false, window, cx),
                ))
                .child(ReaderOutlineButton {
                    shell: cx.entity(),
                    theme: theme.clone(),
                }),
        )
        // 2 px accent reading-progress bar along the strip's bottom border.
        .child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(2.))
                .when(reading_progress > 0.0, |bar| {
                    bar.child(
                        div()
                            .h_full()
                            .w(relative(reading_progress))
                            .bg(rgb(theme.accent)),
                    )
                }),
        );

    let eyebrow_meta = format_reader_eyebrow(meta, report);

    let mut scroll_children: Vec<AnyElement> = Vec::new();
    let mut target_scroll_child: Option<usize> = None;

    match state.view_mode {
        ReaderViewMode::Rendered => {
            let header_pres = extract_header_presentation(&state.result.document);
            let headings_snapshot = report.headings.clone();
            let shell_weak = cx.entity().downgrade();
            let link_handler: LinkClickHandler = Rc::new(move |href, window, cx| {
                let trimmed = href.trim();
                if let Some(frag) = trimmed.strip_prefix('#') {
                    let needle = slugify_title(frag);
                    if let Some(h_idx) = headings_snapshot.iter().position(|h| {
                        h.id.as_deref() == Some(frag)
                            || h.id.as_deref() == Some(needle.as_str())
                            || slugify_title(&h.text) == needle
                    }) {
                        let _ = shell_weak.update(cx, |shell, cx| {
                            shell.select_reader_heading(h_idx, cx);
                        });
                    }
                    return;
                }
                if let Some(page) = Page::resolve(trimmed) {
                    let _ = shell_weak.update(cx, |shell, cx| {
                        shell.navigate_to(page, window, cx);
                    });
                }
            });

            if report.confidence == Confidence::Low {
                scroll_children.push(
                    div()
                        .flex_none()
                        .w_full()
                        .max_w(px(column_max_w))
                        .mb(px(20.))
                        .px(px(12.))
                        .py(px(8.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.hairline))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme.text_ui()))
                                .text_color(rgb(theme.warning))
                                .child("Low extraction confidence for this page."),
                        )
                        .child(text_tab(
                            "reader-low-conf-full",
                            "Try Full mode",
                            "Switch to Full document extraction",
                            None,
                            true,
                            |this, _, cx| this.set_reader_extract_mode(ExtractMode::Full, cx),
                        ))
                        .into_any_element(),
                );
            }

            let title_size = (s * 2.0).round();
            let title_lh = (title_size * 1.15).round();
            let header_child_idx = scroll_children.len();
            scroll_children.push(
                div()
                    .flex_none()
                    .w_full()
                    .max_w(px(column_max_w))
                    .font_family(prose_font.clone())
                    .pb(px(18.))
                    .mb(px(28.))
                    .border_b_1()
                    .border_color(rgb(theme.hairline))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .font_family(theme.font_sans.clone())
                            .text_size(px(theme.text_meta().max(12.)))
                            .text_color(rgb(theme.muted))
                            .child(eyebrow_meta),
                    )
                    .children(header_pres.kickers.into_iter().map(|kicker| {
                        div()
                            .font_family(theme.font_sans.clone())
                            .text_size(px((s * 0.85).round().max(12.)))
                            .text_color(rgb(theme.muted))
                            .child(kicker)
                    }))
                    .when_some(header_pres.title, |hdr, title| {
                        hdr.child(
                            div()
                                .text_size(px(title_size))
                                .line_height(px(title_lh))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme.foreground))
                                .child(title),
                        )
                    })
                    .into_any_element(),
            );

            let mut render_ctx = BlockRenderContext {
                heading_cursor: 0,
                inline_id: 0,
                selected_heading: state.selected_heading,
                on_link_click: Some(link_handler),
                theme,
            };

            for (block_idx, block) in state.result.document.blocks.iter().enumerate() {
                if header_pres.skipped_kicker_blocks.contains(&block_idx) {
                    continue;
                }
                if header_pres.skipped_h1_block == Some(block_idx) {
                    if state.selected_heading == Some(render_ctx.heading_cursor) {
                        target_scroll_child = Some(header_child_idx);
                    }
                    render_ctx.heading_cursor = render_ctx.heading_cursor.saturating_add(1);
                    continue;
                }
                let heading_before = render_ctx.heading_cursor;
                let rendered = render_block(block, s, &mut render_ctx);
                let child_idx = scroll_children.len();
                if let Some(sel) = state.selected_heading
                    && sel >= heading_before
                    && sel < render_ctx.heading_cursor
                {
                    target_scroll_child = Some(child_idx);
                }
                scroll_children.push(
                    div()
                        .flex_none()
                        .w_full()
                        .max_w(px(column_max_w))
                        .font_family(prose_font.clone())
                        .child(rendered)
                        .into_any_element(),
                );
            }

            if let Some(footnotes) = render_footnotes(&state.result.document, s, &mut render_ctx) {
                scroll_children.push(
                    div()
                        .flex_none()
                        .w_full()
                        .max_w(px(column_max_w))
                        .font_family(prose_font)
                        .child(footnotes)
                        .into_any_element(),
                );
            }
        }
        ReaderViewMode::RawMarkdown => {
            let raw_text = state.result.markdown.clone();
            let mono_size = (s - 1.5).max(12.);
            let mono_lh = (mono_size * 1.55).round();
            scroll_children.push(
                div()
                    .flex_none()
                    .w_full()
                    .max_w(px(column_max_w))
                    .pb(px(14.))
                    .mb(px(22.))
                    .border_b_1()
                    .border_color(rgb(theme.hairline))
                    .text_size(px(theme.text_meta().max(12.)))
                    .text_color(rgb(theme.muted))
                    .child(format!("Markdown · {eyebrow_meta}"))
                    .into_any_element(),
            );
            scroll_children.push(
                div()
                    .flex_none()
                    .w_full()
                    .max_w(px(column_max_w))
                    .font_family(theme.font_mono.clone())
                    .text_size(px(mono_size))
                    .line_height(px(mono_lh))
                    .text_color(rgb(theme.foreground))
                    .child(raw_text)
                    .into_any_element(),
            );
        }
    }

    // Bottom editorial breathing spacer (`pb(96)` reliably scrollable in flex containers).
    scroll_children.push(div().h(px(96.)).flex_none().into_any_element());

    if state.selected_heading != state.last_scrolled_heading.get() {
        state.last_scrolled_heading.set(state.selected_heading);
        if let Some(child_ix) = target_scroll_child {
            state.scroll_handle.scroll_to_top_of_item(child_ix);
        }
    }

    div()
        .id("reader-viewport")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(rgb(theme.background))
        .flex()
        .flex_col()
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(|this, _, window, cx| {
                this.focus_page(window, cx);
            }),
        )
        .child(reader_strip)
        .child(
            div()
                .id("reader-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&state.scroll_handle)
                .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                .pt(px(64.))
                .px(px(28.))
                .flex()
                .flex_col()
                .items_center()
                .children(scroll_children),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_extracts_embedded_journal_fixture_with_headings_toc_and_view_toggle() {
        let cfg = ReaderConfig::default();
        let mut reader =
            ReaderTabState::from_source(ReaderSource::LocalFixture(Route::Journal), &cfg, true);

        assert_eq!(reader.view_mode, ReaderViewMode::Rendered);
        assert_eq!(reader.extract_mode, ExtractMode::Article);
        assert!(reader.result.report.word_count > 50);
        // Journal fixture has headings synced to About TOC ("Following the Scheldt", "A ferry on demand", "The long way back").
        assert!(
            reader
                .result
                .report
                .headings
                .iter()
                .any(|h| h.text.contains("ferry"))
        );
        assert!(reader.result.markdown.contains("Schellebelle"));

        // Ctrl+Alt+M switches Rendered <-> RawMarkdown cleanly.
        assert_eq!(reader.toggle_view_mode(), ReaderViewMode::RawMarkdown);
        assert_eq!(reader.toggle_view_mode(), ReaderViewMode::Rendered);

        // Copy as Markdown respects configured header format.
        let with_source = reader.markdown_for_copy(ReaderCopyFormat::SourceHeader);
        assert!(with_source.contains("Source:"));
        let body_only = reader.markdown_for_copy(ReaderCopyFormat::Body);
        assert!(!body_only.starts_with("---\n"));

        // Typography size clamps cleanly between 12 and 28 px.
        assert_eq!(reader.adjust_font_size(2.0), 18.0);
        assert_eq!(reader.adjust_font_size(100.0), READER_MAX_FONT_SIZE);
        assert_eq!(reader.adjust_font_size(-100.0), READER_MIN_FONT_SIZE);
    }

    #[test]
    fn markdown_parser_builds_typed_ast_with_frontmatter_headings_alerts_tables_and_code() {
        let md = r#"---
title: "Zero-Copy DMA-BUF Composition"
url: "https://wayland.freedesktop.org/notes/dmabuf"
author: "Elena Lindqvist"
---

# Zero-Copy DMA-BUF Composition

Intro paragraph with **bold**, *italic*, and `vkImportMemoryFdKHR`.

> [!NOTE]
> Single-plane BGRA8 modifiers must match on both producer and consumer.

## Pipeline Stages

- [x] Allocate DMA-BUF
- [ ] Sync timeline semaphore

| Stage | Budget |
| --- | ---: |
| Extract | 15 ms |

```rust
fn import_plane() -> bool { true }
```
"#;
        let res = parse_markdown_to_extract_result(md, "Fallback", None);
        assert_eq!(
            res.document.metadata.title.as_deref(),
            Some("Zero-Copy DMA-BUF Composition")
        );
        assert_eq!(
            res.document.metadata.author.as_deref(),
            Some("Elena Lindqvist")
        );
        assert_eq!(res.report.headings.len(), 2);
        assert_eq!(res.report.headings[1].text, "Pipeline Stages");
        assert!(res.document.blocks.iter().any(|b| matches!(
            b,
            Block::Alert {
                kind: AlertKind::Note,
                ..
            }
        )));
        assert!(
            res.document
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Table { rows, .. } if rows.len() == 1))
        );
        assert!(res.document.blocks.iter().any(|b| matches!(
            b,
            Block::CodeBlock { language: Some(l), .. } if l == "rust"
        )));
    }

    #[test]
    fn reader_deduplicates_h1_lifts_kicker_and_flattens_rich_inlines_cleanly() {
        let cfg = ReaderConfig::default();
        let reader =
            ReaderTabState::from_source(ReaderSource::LocalFixture(Route::Journal), &cfg, true);
        let header = extract_header_presentation(&reader.result.document);
        assert_eq!(header.title.as_deref(), Some("Following the Scheldt"));
        assert!(
            header.skipped_h1_block.is_some(),
            "journal H1 within first 3 blocks should be deduplicated"
        );
        assert!(
            header.kickers.iter().any(|k| k.contains("Field journal")),
            "preceding kicker paragraph should lift above title: {:?}",
            header.kickers
        );

        let eyebrow =
            format_reader_eyebrow(&reader.result.document.metadata, &reader.result.report);
        assert!(eyebrow.contains("min read"));
        assert!(!eyebrow.contains("adapter:"));

        let theme = Theme::default();
        let inlines = parse_inline_markdown(
            "See **bold**, *italic*, `code_fn`, ~~old~~, and [docs](https://example.com/docs).",
        );
        let flat = flatten_inlines(&inlines, &theme);
        assert_eq!(flat.text, "See bold, italic, code_fn, old, and docs.");
        assert_eq!(flat.links.len(), 1);
        assert_eq!(&flat.text[flat.links[0].0.clone()], "docs");
        assert_eq!(flat.links[0].1, "https://example.com/docs");
        assert_eq!(flat.font_overrides.len(), 1);
        assert_eq!(&flat.text[flat.font_overrides[0].0.clone()], "code_fn");
        assert_eq!(flat.font_overrides[0].1, theme.font_mono);
        // Highlights must be strictly sorted, non-overlapping, and keep italic in foreground.
        for pair in flat.highlights.windows(2) {
            assert!(pair[0].0.end <= pair[1].0.start);
        }
        let italic_hl = flat
            .highlights
            .iter()
            .find(|(r, _)| &flat.text[r.clone()] == "italic")
            .expect("italic highlight");
        assert_eq!(italic_hl.1.font_style, Some(FontStyle::Italic));
        assert_eq!(italic_hl.1.color, None);
    }
}
