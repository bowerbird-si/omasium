//! Native GPUI Reader Mode, `DocumentAst` block/inline renderer, offline `.md`
//! Reading List parser, and `Copy as Markdown` emitter (`docs/reader.md`).
//!
//! Renders `omasium_extract::DocumentAst` natively in GPUI using the live Omarchy
//! theme (`theme.rs`) with zero Chromium renderers for offline Reading List items
//! and instant zero-reload switching between Rendered, Raw Markdown (`Ctrl+Alt+M`),
//! and Live Page (`Ctrl+Alt+R`). Also powers live split Markdown preview inside the
//! Maximized `Note` tab (`Ctrl+Alt+E`).

use std::fs;
use std::path::{Path, PathBuf};

use gpui::{AnyElement, Context, FontWeight, Role, div, prelude::*, px, rgb};
use omasium::Route;
use omasium::accessibility::{A11yDocumentState, A11yRole};
use omasium_config::{ReaderConfig, ReaderCopyFormat, ReaderDefaultMode, ReaderFontFamily};
use omasium_extract::{
    AdapterKind, AlertKind, Block, Confidence, DocumentAst, DocumentMetadata, ExtractMode,
    ExtractOptions, ExtractResult, ExtractionReport, HeaderFormat, HeadingOutlineEntry, Inline,
    ListItem, TableAlign, emit_markdown, extract_html,
};

use crate::{Shell, Theme};

use super::origin::{canonical_url, host_from_url};

const ALERT_BLUE: u32 = 0x7daea3;
const ALERT_GREEN: u32 = 0xa9b665;
const ALERT_PURPLE: u32 = 0xd3869b;
const ALERT_YELLOW: u32 = 0xd8a657;
const ALERT_RED: u32 = 0xea6962;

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
    }

    /// Toggle cleanly between Rendered AST view and Raw Markdown view (`Ctrl+Alt+M`).
    pub fn toggle_view_mode(&mut self) -> ReaderViewMode {
        self.view_mode = match self.view_mode {
            ReaderViewMode::Rendered => ReaderViewMode::RawMarkdown,
            ReaderViewMode::RawMarkdown => ReaderViewMode::Rendered,
        };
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

/// Render all blocks (and footnotes) of an [`omasium_extract::DocumentAst`] natively in GPUI.
pub fn render_document_ast_blocks(
    doc: &DocumentAst,
    base_font_size: f32,
    selected_heading: Option<usize>,
    theme: &Theme,
) -> Vec<AnyElement> {
    let mut heading_cursor = 0usize;
    let mut elements = Vec::with_capacity(doc.blocks.len() + 1);
    for block in &doc.blocks {
        elements.push(render_block(
            block,
            base_font_size,
            &mut heading_cursor,
            selected_heading,
            theme,
        ));
    }
    if !doc.footnotes.is_empty() {
        let footnotes = div()
            .mt(px(16.))
            .pt(px(12.))
            .border_t_1()
            .border_color(rgb(theme.border))
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .text_size(px((base_font_size - 3.0).max(11.)))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.secondary))
                    .child("Footnotes"),
            )
            .children(doc.footnotes.iter().map(|fn_def| {
                let mut dummy = usize::MAX;
                div()
                    .flex()
                    .gap(px(8.))
                    .text_size(px((base_font_size - 2.0).max(11.)))
                    .text_color(rgb(theme.secondary))
                    .child(div().flex_none().child(format!("[{}]", fn_def.id)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .children(fn_def.blocks.iter().map(|b| {
                                render_block(
                                    b,
                                    (base_font_size - 2.0).max(11.),
                                    &mut dummy,
                                    None,
                                    theme,
                                )
                            })),
                    )
            }))
            .into_any_element();
        elements.push(footnotes);
    }
    elements
}

fn render_inlines(inlines: &[Inline], font_size: f32, theme: &Theme) -> AnyElement {
    let has_rich_inline = inlines.iter().any(|i| {
        matches!(
            i,
            Inline::Code(_)
                | Inline::Strong(_)
                | Inline::Emphasis(_)
                | Inline::Link { .. }
                | Inline::MathInline(_)
                | Inline::FootnoteRef(_)
        )
    });
    if !has_rich_inline {
        return div()
            .text_size(px(font_size))
            .line_height(px(font_size * 1.55))
            .text_color(rgb(theme.foreground))
            .child(inlines_to_plain_text(inlines))
            .into_any_element();
    }

    div()
        .flex()
        .flex_wrap()
        .items_baseline()
        .gap_x(px(3.))
        .text_size(px(font_size))
        .line_height(px(font_size * 1.55))
        .text_color(rgb(theme.foreground))
        .children(
            inlines
                .iter()
                .map(|inline| render_single_inline(inline, font_size, theme)),
        )
        .into_any_element()
}

fn render_single_inline(inline: &Inline, font_size: f32, theme: &Theme) -> AnyElement {
    match inline {
        Inline::Text(text) => div().child(text.clone()).into_any_element(),
        Inline::Code(code) => div()
            .px(px(4.))
            .py(px(1.))
            .rounded(px(3.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.border))
            .font_family(theme.font.clone())
            .text_size(px((font_size - 1.5).max(11.)))
            .text_color(rgb(theme.accent))
            .child(code.clone())
            .into_any_element(),
        Inline::Strong(inner) => div()
            .font_weight(FontWeight::BOLD)
            .child(inlines_to_plain_text(inner))
            .into_any_element(),
        Inline::Emphasis(inner) => div()
            .italic()
            .text_color(rgb(theme.secondary))
            .child(inlines_to_plain_text(inner))
            .into_any_element(),
        Inline::Strikethrough(inner) => div()
            .line_through()
            .text_color(rgb(theme.secondary))
            .child(inlines_to_plain_text(inner))
            .into_any_element(),
        Inline::Link { href, content, .. } => {
            let label = inlines_to_plain_text(content);
            let display = if label.is_empty() {
                href.clone()
            } else {
                label
            };
            div()
                .underline()
                .text_color(rgb(theme.accent))
                .child(display)
                .into_any_element()
        }
        Inline::Image { alt, src, .. } => div()
            .px(px(5.))
            .py(px(1.))
            .rounded(px(3.))
            .bg(rgb(theme.field))
            .text_size(px((font_size - 2.0).max(11.)))
            .text_color(rgb(theme.secondary))
            .child(if alt.is_empty() {
                format!("[Image: {src}]")
            } else {
                format!("[Image: {alt}]")
            })
            .into_any_element(),
        Inline::MathInline(tex) => div()
            .px(px(4.))
            .rounded(px(3.))
            .bg(rgb(theme.field))
            .font_family(theme.font.clone())
            .text_color(rgb(theme.sun))
            .child(tex.clone())
            .into_any_element(),
        Inline::FootnoteRef(id) => div()
            .text_size(px((font_size - 3.0).max(10.)))
            .text_color(rgb(theme.accent))
            .child(format!("[{id}]"))
            .into_any_element(),
        Inline::SoftBreak => div().child(" ").into_any_element(),
        Inline::HardBreak => div().w_full().h(px(2.)).into_any_element(),
    }
}

fn render_block(
    block: &Block,
    font_size: f32,
    heading_cursor: &mut usize,
    selected_heading: Option<usize>,
    theme: &Theme,
) -> AnyElement {
    match block {
        Block::Heading { level, content, .. } => {
            let idx = *heading_cursor;
            *heading_cursor = heading_cursor.saturating_add(1);
            let is_selected = selected_heading == Some(idx);
            let scale = match level {
                1 => 1.65,
                2 => 1.35,
                3 => 1.18,
                4 => 1.06,
                _ => 1.0,
            };
            let h_size = (font_size * scale).round();
            div()
                .mt(px(if *level <= 2 { 18. } else { 12. }))
                .mb(px(4.))
                .when(is_selected, |el| {
                    el.pl(px(8.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .bg(rgb(theme.selection))
                        .border_l_2()
                        .border_color(rgb(theme.accent))
                })
                .text_size(px(h_size))
                .line_height(px(h_size * 1.25))
                .font_weight(if *level <= 2 {
                    FontWeight::BOLD
                } else {
                    FontWeight::SEMIBOLD
                })
                .text_color(rgb(theme.foreground))
                .child(inlines_to_plain_text(content))
                .into_any_element()
        }
        Block::Paragraph(inlines) => div()
            .my(px(4.))
            .child(render_inlines(inlines, font_size, theme))
            .into_any_element(),
        Block::CodeBlock { language, code } => div()
            .my(px(8.))
            .rounded(px(6.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.border))
            .overflow_hidden()
            .flex()
            .flex_col()
            .when_some(language.clone(), |el, lang| {
                el.child(
                    div()
                        .px(px(10.))
                        .py(px(4.))
                        .border_b_1()
                        .border_color(rgb(theme.border))
                        .text_size(px(10.))
                        .font_family(theme.font.clone())
                        .text_color(rgb(theme.secondary))
                        .child(lang),
                )
            })
            .child(
                div()
                    .p(px(10.))
                    .font_family(theme.font.clone())
                    .text_size(px((font_size - 2.0).max(11.)))
                    .line_height(px((font_size - 2.0).max(11.) * 1.45))
                    .text_color(rgb(theme.foreground))
                    .child(code.clone()),
            )
            .into_any_element(),
        Block::BlockQuote(inner) => div()
            .my(px(6.))
            .pl(px(12.))
            .py(px(4.))
            .border_l_2()
            .border_color(rgb(theme.accent))
            .bg(rgb(theme.field))
            .rounded_r(px(4.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .children(
                inner
                    .iter()
                    .map(|b| render_block(b, font_size, heading_cursor, selected_heading, theme)),
            )
            .into_any_element(),
        Block::Alert { kind, blocks } => {
            let color = match kind {
                AlertKind::Note => ALERT_BLUE,
                AlertKind::Tip => ALERT_GREEN,
                AlertKind::Important => ALERT_PURPLE,
                AlertKind::Warning => ALERT_YELLOW,
                AlertKind::Caution => ALERT_RED,
            };
            div()
                .my(px(8.))
                .p(px(10.))
                .rounded(px(5.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.border))
                .border_l_4()
                .border_color(rgb(color))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(color))
                        .child(kind.gfm_tag()),
                )
                .children(
                    blocks.iter().map(|b| {
                        render_block(b, font_size, heading_cursor, selected_heading, theme)
                    }),
                )
                .into_any_element()
        }
        Block::List {
            ordered,
            start,
            items,
        } => div()
            .my(px(6.))
            .pl(px(10.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .children(items.iter().enumerate().map(|(idx, item)| {
                let marker = match item.checked {
                    Some(true) => "☑".to_owned(),
                    Some(false) => "☐".to_owned(),
                    None if *ordered => format!("{}.", start + idx as u64),
                    None => "•".to_owned(),
                };
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_none()
                            .min_w(px(18.))
                            .text_size(px(font_size))
                            .line_height(px(font_size * 1.55))
                            .text_color(rgb(theme.accent))
                            .child(marker),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(item.blocks.iter().map(|b| {
                                render_block(b, font_size, heading_cursor, selected_heading, theme)
                            })),
                    )
            }))
            .into_any_element(),
        Block::Table {
            headers,
            alignments,
            rows,
        } => {
            let align_cell = |col_idx: usize| -> gpui::Div {
                let mut cell = div().flex_1().min_w_0().px(px(8.)).py(px(5.));
                if let Some(TableAlign::Right) = alignments.get(col_idx) {
                    cell = cell.flex().justify_end();
                } else if let Some(TableAlign::Center) = alignments.get(col_idx) {
                    cell = cell.flex().justify_center();
                }
                cell
            };
            div()
                .my(px(8.))
                .rounded(px(5.))
                .border_1()
                .border_color(rgb(theme.border))
                .overflow_hidden()
                .flex()
                .flex_col()
                .when(!headers.is_empty(), |tbl| {
                    tbl.child(
                        div()
                            .flex()
                            .bg(rgb(theme.field))
                            .border_b_1()
                            .border_color(rgb(theme.border))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px((font_size - 1.5).max(11.)))
                            .children(headers.iter().enumerate().map(|(c_idx, h)| {
                                align_cell(c_idx).child(inlines_to_plain_text(h))
                            })),
                    )
                })
                .children(rows.iter().enumerate().map(|(r_idx, row)| {
                    div()
                        .flex()
                        .when(r_idx > 0, |el| {
                            el.border_t_1().border_color(rgb(theme.border))
                        })
                        .text_size(px((font_size - 1.5).max(11.)))
                        .children(row.iter().enumerate().map(|(c_idx, cell)| {
                            align_cell(c_idx).child(inlines_to_plain_text(cell))
                        }))
                }))
                .into_any_element()
        }
        Block::MathBlock { tex } => div()
            .my(px(8.))
            .p(px(10.))
            .rounded(px(5.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.border))
            .font_family(theme.font.clone())
            .text_size(px((font_size - 1.0).max(12.)))
            .text_color(rgb(theme.sun))
            .child(tex.clone())
            .into_any_element(),
        Block::Figure {
            src,
            alt,
            title,
            caption,
        } => {
            let cap_text = caption
                .as_ref()
                .map(|c| inlines_to_plain_text(c))
                .or_else(|| title.clone())
                .unwrap_or_else(|| alt.clone());
            div()
                .my(px(10.))
                .p(px(10.))
                .rounded(px(6.))
                .bg(rgb(theme.field))
                .border_1()
                .border_color(rgb(theme.border))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(
                    div()
                        .text_size(px((font_size - 2.0).max(11.)))
                        .text_color(rgb(theme.secondary))
                        .child(if alt.is_empty() {
                            format!("Figure · {src}")
                        } else {
                            format!("Figure · {alt}")
                        }),
                )
                .when(!cap_text.is_empty(), |el| {
                    el.child(
                        div()
                            .italic()
                            .text_size(px((font_size - 2.5).max(11.)))
                            .text_color(rgb(theme.foreground))
                            .child(cap_text),
                    )
                })
                .into_any_element()
        }
        Block::DefinitionList(items) => div()
            .my(px(6.))
            .flex()
            .flex_col()
            .gap(px(6.))
            .children(items.iter().map(|item| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(font_size))
                            .child(inlines_to_plain_text(&item.term)),
                    )
                    .children(item.definitions.iter().map(|def| {
                        div()
                            .pl(px(14.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(def.iter().map(|b| {
                                render_block(b, font_size, heading_cursor, selected_heading, theme)
                            }))
                    }))
            }))
            .into_any_element(),
        Block::ThematicBreak => div()
            .my(px(14.))
            .h(px(1.))
            .w_full()
            .bg(rgb(theme.border))
            .into_any_element(),
        Block::OmittedFrameNotice { origin, src } => div()
            .my(px(8.))
            .px(px(10.))
            .py(px(6.))
            .rounded(px(4.))
            .bg(rgb(theme.field))
            .border_1()
            .border_color(rgb(theme.border))
            .text_size(px(11.))
            .text_color(rgb(theme.secondary))
            .child(format!("Cross-origin frame omitted: {origin} ({src})"))
            .into_any_element(),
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
    let column_max_w = (state.measure_ch as f32 * state.font_size * 0.58).clamp(480.0, 960.0);

    let strip_btn =
        |id: &'static str,
         label: &'static str,
         active: bool,
         on_click: fn(&mut Shell, &mut gpui::Window, &mut Context<Shell>)| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .cursor_pointer()
                .px(px(7.))
                .py(px(3.))
                .rounded(px(4.))
                .text_size(px(11.))
                .bg(rgb(if active { theme.selection } else { theme.field }))
                .text_color(rgb(if active {
                    theme.accent
                } else {
                    theme.secondary
                }))
                .hover(|s| s.bg(rgb(theme.selection)).text_color(rgb(theme.foreground)))
                .on_click(cx.listener(move |this, _, window, cx| on_click(this, window, cx)))
                .child(label)
        };

    let reader_strip = div()
        .id("reader-strip")
        .flex_none()
        .w_full()
        .px(px(12.))
        .py(px(5.))
        .bg(rgb(theme.field))
        .border_b_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(strip_btn(
                    "reader-view-rendered",
                    "Reader",
                    state.view_mode == ReaderViewMode::Rendered,
                    |this, _, cx| this.set_reader_view_mode(ReaderViewMode::Rendered, cx),
                ))
                .child(strip_btn(
                    "reader-view-markdown",
                    "Markdown",
                    state.view_mode == ReaderViewMode::RawMarkdown,
                    |this, _, cx| this.set_reader_view_mode(ReaderViewMode::RawMarkdown, cx),
                ))
                .child(strip_btn(
                    "reader-view-live",
                    "Live page",
                    false,
                    |this, window, cx| this.exit_reader_mode(window, cx),
                ))
                .child(div().w(px(1.)).h(px(14.)).mx(px(4.)).bg(rgb(theme.border)))
                .child(strip_btn(
                    "reader-mode-article",
                    "Article",
                    state.extract_mode == ExtractMode::Article,
                    |this, _, cx| this.set_reader_extract_mode(ExtractMode::Article, cx),
                ))
                .child(strip_btn(
                    "reader-mode-full",
                    "Full",
                    state.extract_mode == ExtractMode::Full,
                    |this, _, cx| this.set_reader_extract_mode(ExtractMode::Full, cx),
                )),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(strip_btn("reader-font-dec", "A-", false, |this, _, cx| {
                    this.adjust_reader_font_size(-1.0, cx)
                }))
                .child(
                    div()
                        .text_size(px(10.))
                        .text_color(rgb(theme.secondary))
                        .child(format!("{:.0}px", state.font_size)),
                )
                .child(strip_btn("reader-font-inc", "A+", false, |this, _, cx| {
                    this.adjust_reader_font_size(1.0, cx)
                }))
                .child(strip_btn(
                    "reader-font-family",
                    match state.font_family {
                        ReaderFontFamily::Sans => "Sans",
                        ReaderFontFamily::Serif => "Serif",
                    },
                    false,
                    |this, _, cx| this.toggle_reader_font_family(cx),
                ))
                .child(div().w(px(1.)).h(px(14.)).mx(px(4.)).bg(rgb(theme.border)))
                .child(strip_btn(
                    "reader-copy-md",
                    "Copy Markdown",
                    false,
                    |this, _, cx| this.copy_active_markdown(cx),
                ))
                .child(strip_btn(
                    "reader-save-rl",
                    "Save to Read",
                    false,
                    |this, window, cx| this.save_active_to_reading_list(false, window, cx),
                ))
                .child(strip_btn(
                    "reader-outline-btn",
                    "Outline",
                    false,
                    |this, window, cx| {
                        this.open_right_panel_tab(omasium_config::PanelTab::About, window, cx)
                    },
                )),
        );

    let meta_line = {
        let mut parts = Vec::new();
        if let Some(site) = &meta.site
            && !site.is_empty()
        {
            parts.push(site.clone());
        }
        if let Some(author) = &meta.author {
            parts.push(author.clone());
        }
        if let Some(published) = &meta.published {
            parts.push(published.clone());
        }
        parts.push(format!("{} words", report.word_count));
        parts.push(format!("{} min read", report.reading_time_min.max(1)));
        parts.push(if state.is_offline_file() {
            "Offline .md · 0 Chromium tabs".to_owned()
        } else {
            format!("adapter: {}", report.adapter.as_str())
        });
        parts.join(" · ")
    };

    let body_content: AnyElement = match state.view_mode {
        ReaderViewMode::Rendered => {
            let blocks = render_document_ast_blocks(
                &state.result.document,
                state.font_size,
                state.selected_heading,
                theme,
            );
            let show_header_title = meta.title.as_ref().is_some_and(|t| {
                !matches!(
                    state.result.document.blocks.first(),
                    Some(Block::Heading { level: 1, content, .. })
                    if inlines_to_plain_text(content).eq_ignore_ascii_case(t)
                )
            });
            div()
                .w_full()
                .max_w(px(column_max_w))
                .flex()
                .flex_col()
                .gap(px(4.))
                .when(report.confidence == Confidence::Low, |col| {
                    col.child(
                        div()
                            .mb(px(8.))
                            .p(px(10.))
                            .rounded(px(5.))
                            .bg(rgb(theme.field))
                            .border_1()
                            .border_color(rgb(theme.sun))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(theme.sun))
                                    .child("Low extraction confidence for this page."),
                            )
                            .child(strip_btn(
                                "reader-low-conf-full",
                                "Try Full mode",
                                false,
                                |this, _, cx| this.set_reader_extract_mode(ExtractMode::Full, cx),
                            )),
                    )
                })
                .child(
                    div()
                        .pb(px(10.))
                        .mb(px(8.))
                        .border_b_1()
                        .border_color(rgb(theme.border))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme.secondary))
                                .child(meta_line),
                        )
                        .when(show_header_title, |hdr| {
                            hdr.child(
                                div()
                                    .text_size(px((state.font_size * 1.7).round()))
                                    .line_height(px((state.font_size * 1.7).round() * 1.2))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(theme.foreground))
                                    .child(meta.title.clone().unwrap_or_default()),
                            )
                        }),
                )
                .children(blocks)
                .into_any_element()
        }
        ReaderViewMode::RawMarkdown => {
            let raw_text = state.result.markdown.clone();
            div()
                .w_full()
                .max_w(px(column_max_w))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(theme.secondary))
                        .child(format!("Raw GFM Markdown · {meta_line}")),
                )
                .child(
                    div()
                        .p(px(14.))
                        .rounded(px(6.))
                        .bg(rgb(theme.field))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .font_family(theme.font.clone())
                        .text_size(px((state.font_size - 2.0).max(11.)))
                        .line_height(px((state.font_size - 2.0).max(11.) * 1.5))
                        .text_color(rgb(theme.foreground))
                        .child(raw_text),
                )
                .into_any_element()
        }
    };

    div()
        .id("reader-viewport")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(rgb(theme.background))
        .flex()
        .flex_col()
        .child(reader_strip)
        .child(
            div()
                .id("reader-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(28.))
                .py(px(24.))
                .flex()
                .flex_col()
                .items_center()
                .child(body_content),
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
}
