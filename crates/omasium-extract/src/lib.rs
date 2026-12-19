//! Pure-Rust DOM-to-Markdown extraction pipeline for Omasium (`BWB-1490`–`BWB-1494`).
//!
//! Runs in four deterministic stages with zero Chromium/CEF and zero network dependencies:
//! 1. HTML5 arena parsing (`html5ever`) + metadata harvest + visibility/security pruning.
//! 2. Hybrid extraction (`Article` with site-shape adapters & readability scoring,
//!    `Full`, or `Selection` with semantic ancestor preservation).
//! 3. Typed `DocumentAst` construction shared with GPUI Reader Mode.
//! 4. Canonical GitHub-Flavored Markdown emission + safe YAML frontmatter.

pub mod adapters;
pub mod ast;
mod boilerplate;
pub mod convert;
pub mod dom;
pub mod emit;
mod hackernews;
pub mod metadata;
pub mod news;
pub mod prune;
mod sites;
pub mod snapshot;
pub mod url_hygiene;

pub use ast::{
    AdapterKind, AlertKind, Block, Confidence, DefinitionItem, DocumentAst, DocumentMetadata,
    ExtractError, ExtractMode, ExtractOptions, ExtractResult, ExtractionReport, FootnoteDefinition,
    HeaderFormat, HeadingOutlineEntry, Inline, ListItem, OmittedFrame, SelectionAncestor,
    TableAlign,
};
pub use emit::{choose_code_fence, emit_markdown};
pub use snapshot::{LIVE_DOM_SNAPSHOT_MAX_HTML_BYTES, LiveDomSnapshot, live_dom_snapshot_js};
pub use url_hygiene::{UrlOutcome, has_dangerous_scheme, sanitize_and_resolve_url};

use url::Url;

/// Extracts a typed [`DocumentAst`], canonical GFM Markdown, and [`ExtractionReport`]
/// from an HTML document or fragment.
pub fn extract_html(html: &str, options: &ExtractOptions) -> Result<ExtractResult, ExtractError> {
    let parsed_base = match &options.base_url {
        Some(raw) if !raw.trim().is_empty() => {
            let u = Url::parse(raw.trim()).map_err(|source| ExtractError::InvalidBaseUrl {
                url: raw.clone(),
                source,
            })?;
            Some(u)
        }
        _ => None,
    };

    // Parse full document unless extracting a standalone fragment with explicit Selection ancestors.
    let use_fragment_parser = matches!(options.mode, ExtractMode::Selection)
        && !options.selection_ancestors.is_empty()
        && !html.contains("<html")
        && !html.contains("<body");

    let dom = if use_fragment_parser {
        let context_tag = match options.selection_ancestors.last() {
            Some(SelectionAncestor::Table { .. }) => "tbody",
            Some(SelectionAncestor::List { ordered: true, .. }) => "ol",
            Some(SelectionAncestor::List { ordered: false, .. }) => "ul",
            Some(SelectionAncestor::CodeBlock { .. }) => "pre",
            _ => "body",
        };
        dom::Dom::parse_fragment_in_context(html, context_tag)
    } else {
        dom::Dom::parse_document(html)
    };

    // Harvest structured metadata BEFORE pruning `<head>` / JSON-LD `<script>`.
    let harvested = metadata::harvest_metadata(&dom, options, parsed_base.as_ref());
    let effective_base = harvested.effective_base_url.as_ref();

    // Stage 1: Visibility, prompt-injection, security & cross-origin frame pruning.
    let prune_res = prune::prune_dom(&dom, options, effective_base);

    // Stage 2 & 3: Site-shape adapters / readability / full / selection -> DocumentAst.
    let stage2 = adapters::extract_blocks(&dom, &prune_res, options, effective_base);

    let mut metadata = harvested.metadata;
    metadata.adapter = stage2.adapter;
    if metadata.author.is_none() {
        metadata.author = stage2.hints.author.clone();
    }
    if metadata.published.is_none() {
        metadata.published = stage2
            .hints
            .published
            .as_deref()
            .map(metadata::normalize_date_str);
    }
    metadata.mode = options.mode;

    let mut document = DocumentAst {
        metadata,
        blocks: stage2.blocks,
        footnotes: stage2.footnotes,
    };

    // Stage 4: Word count, reading time, outline TOC, and canonical GFM emission.
    let (word_count, reading_time_min, headings) = emit::analyze_document(&document);
    document.metadata.word_count = word_count;
    document.metadata.reading_time_min = reading_time_min;

    let markdown = emit::emit_markdown(&document, options.header);

    let report = ExtractionReport {
        mode: options.mode,
        adapter: stage2.adapter,
        confidence: stage2.confidence,
        stripped_nodes: prune_res.stripped_nodes + stage2.extra_stripped_nodes,
        stripped_hidden_nodes: prune_res.stripped_hidden_nodes,
        sanitized_urls: stage2.sanitized_urls,
        omitted_cross_origin_frames: prune_res.omitted_frames,
        word_count,
        reading_time_min,
        headings,
    };

    Ok(ExtractResult {
        document,
        markdown,
        report,
    })
}
