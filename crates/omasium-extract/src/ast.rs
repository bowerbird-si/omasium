//! Typed Document AST, extraction options, and diagnostics for `omasium-extract`
//! (`BWB-1490`, `docs/reader.md`).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Extraction scope (`docs/reader.md` §2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractMode {
    /// Isolate primary reading body and metadata, stripping navigation/ads/boilerplate.
    #[default]
    Article,
    /// Preserve all visible page landmarks and content in reading order.
    Full,
    /// Extract only a selected DOM Range / fragment while preserving semantic ancestor wrappers.
    Selection,
}

/// Optional header prepended to rendered Markdown (`docs/reader.md` §4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderFormat {
    /// Pure Markdown body only.
    #[default]
    None,
    /// `# Title` + `Source: <url>` header (`reader.copy_format = "source_header"`).
    SourceHeader,
    /// Canonical YAML frontmatter (`reader.copy_format = "frontmatter"` / Reading List).
    Frontmatter,
}

/// Site-shape adapter selected during extraction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    /// Wikipedia / MediaWiki encyclopedia articles.
    Wikipedia,
    /// GitHub / GitLab / Forgejo PRs, issues, review threads, and diffs.
    #[serde(rename = "github")]
    GitHub,
    /// Rustdoc, MDN, Docusaurus, Sphinx, VitePress technical documentation.
    Documentation,
    /// Threaded discussions (Lobsters, Reddit, generic forums).
    Forum,
    /// Hacker News (`news.ycombinator.com`) item pages: submission header,
    /// Ask/Show HN self-text, and the nested comment tree.
    HackerNews,
    /// Standard article / technical blog readability scorer.
    Article,
    /// Generic full-page or selection converter.
    #[default]
    Generic,
}

impl AdapterKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wikipedia => "wikipedia",
            Self::GitHub => "github",
            Self::Documentation => "documentation",
            Self::Forum => "forum",
            Self::HackerNews => "hacker_news",
            Self::Article => "article",
            Self::Generic => "generic",
        }
    }
}

/// Honest extraction confidence signal (`docs/reader.md` §2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    #[default]
    Medium,
    Low,
}

/// Canonical GFM alert callout type (`> [!NOTE]`, etc.).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    #[must_use]
    pub const fn gfm_tag(self) -> &'static str {
        match self {
            Self::Note => "NOTE",
            Self::Tip => "TIP",
            Self::Important => "IMPORTANT",
            Self::Warning => "WARNING",
            Self::Caution => "CAUTION",
        }
    }
}

/// Column alignment in a GFM data table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableAlign {
    #[default]
    None,
    Left,
    Center,
    Right,
}

/// Semantic ancestor context supplied for `ExtractMode::Selection` when extracting
/// a partial DOM Range fragment (e.g. 3 lines inside `<pre><code>` or 3 `<tr>` rows).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelectionAncestor {
    CodeBlock {
        language: Option<String>,
    },
    Table {
        headers: Vec<String>,
        #[serde(default)]
        alignments: Vec<TableAlign>,
    },
    List {
        ordered: bool,
        start: u64,
    },
    BlockQuote,
}

/// Configuration options for a single DOM-to-Markdown extraction pass.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractOptions {
    pub mode: ExtractMode,
    /// Document URL used for relative URL resolution, site-shape detection,
    /// and cross-origin iframe detection.
    pub base_url: Option<String>,
    /// Optional header / frontmatter format prepended to Markdown output.
    pub header: HeaderFormat,
    /// Strip known tracking query parameters (`utm_*`, `fbclid`, `gclid`, `mc_*`, etc.).
    pub strip_tracking_params: bool,
    /// Optional site-specific CSS selectors to strip (`sites[host].reader.strip`).
    pub extra_strip_selectors: Vec<String>,
    /// Optional ISO-8601 `saved_at` timestamp included in YAML frontmatter.
    pub saved_at: Option<String>,
    /// Optional semantic ancestor wrappers (outermost-to-innermost) for `Selection` mode.
    pub selection_ancestors: Vec<SelectionAncestor>,
    /// Keep explicit `<dialog>` / `[role="dialog"]` / `[role="alertdialog"]` elements
    /// instead of pruning them in Stage 1 (opt-in for automation `ExtractMode::Full`;
    /// defaults to `false` so Reader Mode stays clean).
    #[serde(default)]
    pub include_dialogs: bool,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            mode: ExtractMode::Article,
            base_url: None,
            header: HeaderFormat::None,
            strip_tracking_params: true,
            extra_strip_selectors: Vec::new(),
            saved_at: None,
            selection_ancestors: Vec::new(),
            include_dialogs: false,
        }
    }
}

/// Harvested page metadata (`docs/reader.md` §2 & §4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    pub word_count: usize,
    pub reading_time_min: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<String>,
    pub adapter: AdapterKind,
    pub mode: ExtractMode,
}

/// Heading entry collected for GPUI Reader Mode Outline TOC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadingOutlineEntry {
    pub level: u8,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Cross-origin `<iframe>` explicitly omitted rather than flattened (`docs/reader.md` §2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmittedFrame {
    pub origin: String,
    pub src: String,
}

/// Structured extraction diagnostics returned alongside AST and Markdown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractionReport {
    pub mode: ExtractMode,
    pub adapter: AdapterKind,
    pub confidence: Confidence,
    pub stripped_nodes: usize,
    pub stripped_hidden_nodes: usize,
    pub sanitized_urls: usize,
    pub omitted_cross_origin_frames: Vec<OmittedFrame>,
    pub word_count: usize,
    pub reading_time_min: u32,
    pub headings: Vec<HeadingOutlineEntry>,
}

/// Typed root Document AST shared between GPUI Reader Mode and the GFM emitter.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentAst {
    pub metadata: DocumentMetadata,
    pub blocks: Vec<Block>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub footnotes: Vec<FootnoteDefinition>,
}

/// Block-level AST node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Heading {
        level: u8,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        content: Vec<Inline>,
    },
    Paragraph(Vec<Inline>),
    CodeBlock {
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<String>,
        code: String,
    },
    BlockQuote(Vec<Block>),
    Alert {
        kind: AlertKind,
        blocks: Vec<Block>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Table {
        headers: Vec<Vec<Inline>>,
        alignments: Vec<TableAlign>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
    MathBlock {
        tex: String,
    },
    Figure {
        src: String,
        alt: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        caption: Option<Vec<Inline>>,
    },
    DefinitionList(Vec<DefinitionItem>),
    ThematicBreak,
    /// Explicit notice emitted where a cross-origin iframe was omitted.
    OmittedFrameNotice {
        origin: String,
        src: String,
    },
}

/// List item inside an ordered, unordered, or GFM task list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    pub blocks: Vec<Block>,
}

/// Term + definition pair inside `<dl>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefinitionItem {
    pub term: Vec<Inline>,
    pub definitions: Vec<Vec<Block>>,
}

/// Footnote definition (`[^id]: ...`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FootnoteDefinition {
    pub id: String,
    pub blocks: Vec<Block>,
}

/// Inline AST node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Inline {
    Text(String),
    Code(String),
    Emphasis(Vec<Inline>),
    Strong(Vec<Inline>),
    Strikethrough(Vec<Inline>),
    Link {
        href: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        content: Vec<Inline>,
    },
    Image {
        src: String,
        alt: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    MathInline(String),
    FootnoteRef(String),
    SoftBreak,
    HardBreak,
}

/// Output of `extract_html` containing the typed AST, canonical GFM Markdown,
/// and extraction diagnostics report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractResult {
    pub document: DocumentAst,
    pub markdown: String,
    pub report: ExtractionReport,
}

/// Errors that can occur during extraction setup.
#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("invalid base URL `{url}`: {source}")]
    InvalidBaseUrl {
        url: String,
        #[source]
        source: url::ParseError,
    },
}
