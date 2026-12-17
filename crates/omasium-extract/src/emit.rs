//! Stage 4: Canonical GFM Markdown emitter, YAML frontmatter serializer,
//! word-count / reading-time analysis, and Outline TOC builder (`docs/reader.md` §2).

use crate::ast::{
    Block, DocumentAst, DocumentMetadata, HeaderFormat, HeadingOutlineEntry, Inline, TableAlign,
};
use crate::convert::inlines_plain_text;

/// Computes total word count, estimated reading minutes (220 wpm), and heading
/// outline entries from a typed [`DocumentAst`].
#[must_use]
pub fn analyze_document(doc: &DocumentAst) -> (usize, u32, Vec<HeadingOutlineEntry>) {
    let mut words = 0usize;
    let mut headings = Vec::new();

    for block in &doc.blocks {
        analyze_block(block, &mut words, &mut headings);
    }
    for fn_def in &doc.footnotes {
        for block in &fn_def.blocks {
            analyze_block(block, &mut words, &mut headings);
        }
    }

    let reading_time_min = if words == 0 {
        0
    } else {
        u32::try_from(words.div_ceil(220)).unwrap_or(u32::MAX)
    };
    (words, reading_time_min, headings)
}

fn analyze_block(block: &Block, words: &mut usize, headings: &mut Vec<HeadingOutlineEntry>) {
    match block {
        Block::Heading { level, id, content } => {
            let text = inlines_plain_text(content);
            *words += text.split_whitespace().count();
            headings.push(HeadingOutlineEntry {
                level: *level,
                text,
                id: id.clone(),
            });
        }
        Block::Paragraph(inlines) => {
            *words += inlines_plain_text(inlines).split_whitespace().count();
        }
        Block::CodeBlock { code, .. } => {
            *words += code.split_whitespace().count();
        }
        Block::BlockQuote(inner) | Block::Alert { blocks: inner, .. } => {
            for b in inner {
                analyze_block(b, words, headings);
            }
        }
        Block::List { items, .. } => {
            for item in items {
                for b in &item.blocks {
                    analyze_block(b, words, headings);
                }
            }
        }
        Block::Table { headers, rows, .. } => {
            for cell in headers {
                *words += inlines_plain_text(cell).split_whitespace().count();
            }
            for row in rows {
                for cell in row {
                    *words += inlines_plain_text(cell).split_whitespace().count();
                }
            }
        }
        Block::MathBlock { tex } => {
            *words += tex.split_whitespace().count();
        }
        Block::Figure { alt, caption, .. } => {
            if let Some(cap) = caption {
                *words += inlines_plain_text(cap).split_whitespace().count();
            } else {
                *words += alt.split_whitespace().count();
            }
        }
        Block::DefinitionList(items) => {
            for item in items {
                *words += inlines_plain_text(&item.term).split_whitespace().count();
                for def in &item.definitions {
                    for b in def {
                        analyze_block(b, words, headings);
                    }
                }
            }
        }
        Block::ThematicBreak | Block::OmittedFrameNotice { .. } => {}
    }
}

/// Emits canonical GitHub-Flavored Markdown (with optional YAML frontmatter or
/// source header) from a [`DocumentAst`].
#[must_use]
pub fn emit_markdown(doc: &DocumentAst, header: HeaderFormat) -> String {
    let mut out = String::new();

    match header {
        HeaderFormat::None => {}
        HeaderFormat::Frontmatter => {
            emit_yaml_frontmatter(&doc.metadata, &mut out);
        }
        HeaderFormat::SourceHeader => {
            if let Some(title) = &doc.metadata.title {
                out.push_str("# ");
                out.push_str(title);
                out.push('\n');
            }
            if let Some(url) = doc
                .metadata
                .canonical_url
                .as_ref()
                .or(doc.metadata.url.as_ref())
            {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str("Source: ");
                out.push_str(url);
                out.push('\n');
            }
        }
    }

    let mut body = String::new();
    emit_blocks(&doc.blocks, &mut body);

    if !doc.footnotes.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        for (idx, fn_def) in doc.footnotes.iter().enumerate() {
            if idx > 0 {
                body.push('\n');
            }
            let mut rendered = String::new();
            emit_blocks(&fn_def.blocks, &mut rendered);
            let mut lines = rendered.lines();
            body.push_str("[^");
            body.push_str(&fn_def.id);
            body.push_str("]: ");
            if let Some(first) = lines.next() {
                body.push_str(first);
            }
            for cont in lines {
                body.push('\n');
                if !cont.is_empty() {
                    body.push_str("    ");
                    body.push_str(cont);
                }
            }
        }
    }

    if !out.is_empty() && !body.is_empty() {
        if !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(&body);
    } else if out.is_empty() {
        out = body;
    }

    // Normalize trailing whitespace per line and ensure single trailing newline if non-empty.
    let mut cleaned = String::with_capacity(out.len() + 1);
    for (idx, line) in out.lines().enumerate() {
        if idx > 0 {
            cleaned.push('\n');
        }
        cleaned.push_str(line.trim_end());
    }
    if !cleaned.is_empty() {
        cleaned.push('\n');
    }
    cleaned
}

fn emit_yaml_frontmatter(meta: &DocumentMetadata, out: &mut String) {
    out.push_str("---\n");
    if let Some(title) = &meta.title {
        out.push_str("title: ");
        out.push_str(&yaml_quote(title));
        out.push('\n');
    }
    if let Some(url) = &meta.url {
        out.push_str("url: ");
        out.push_str(&yaml_quote(url));
        out.push('\n');
    }
    if let Some(canonical) = &meta.canonical_url {
        out.push_str("canonical_url: ");
        out.push_str(&yaml_quote(canonical));
        out.push('\n');
    }
    if let Some(author) = &meta.author {
        out.push_str("author: ");
        out.push_str(&yaml_quote(author));
        out.push('\n');
    }
    if let Some(published) = &meta.published {
        out.push_str("published: ");
        out.push_str(&yaml_quote(published));
        out.push('\n');
    }
    out.push_str(&format!("word_count: {}\n", meta.word_count));
    out.push_str(&format!("reading_time_min: {}\n", meta.reading_time_min));
    if let Some(saved_at) = &meta.saved_at {
        out.push_str("saved_at: ");
        out.push_str(&yaml_quote(saved_at));
        out.push('\n');
    }
    out.push_str("---\n");
}

fn yaml_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn emit_blocks(blocks: &[Block], out: &mut String) {
    for (idx, block) in blocks.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        emit_block(block, out);
    }
}

fn emit_block(block: &Block, out: &mut String) {
    match block {
        Block::Heading { level, content, .. } => {
            let clamped = (*level).clamp(1, 6);
            for _ in 0..clamped {
                out.push('#');
            }
            out.push(' ');
            emit_inlines(content, false, out);
        }
        Block::Paragraph(inlines) => {
            let mut rendered = String::new();
            emit_inlines(inlines, false, &mut rendered);
            out.push_str(&escape_leading_block_marker(&rendered));
        }
        Block::CodeBlock { language, code } => {
            let fence = choose_code_fence(code);
            out.push_str(&fence);
            if let Some(lang) = language {
                out.push_str(lang);
            }
            out.push('\n');
            out.push_str(code);
            out.push('\n');
            out.push_str(&fence);
        }
        Block::BlockQuote(inner) => {
            let mut rendered = String::new();
            emit_blocks(inner, &mut rendered);
            for (idx, line) in rendered.lines().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                if line.is_empty() {
                    out.push('>');
                } else {
                    out.push_str("> ");
                    out.push_str(line);
                }
            }
        }
        Block::Alert { kind, blocks } => {
            out.push_str("> [!");
            out.push_str(kind.gfm_tag());
            out.push(']');
            let mut rendered = String::new();
            emit_blocks(blocks, &mut rendered);
            for line in rendered.lines() {
                out.push('\n');
                if line.is_empty() {
                    out.push('>');
                } else {
                    out.push_str("> ");
                    out.push_str(line);
                }
            }
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                let marker = if *ordered {
                    format!("{}. ", *start + idx as u64)
                } else {
                    "- ".to_owned()
                };
                let indent = " ".repeat(marker.len());
                out.push_str(&marker);
                if let Some(checked) = item.checked {
                    out.push_str(if checked { "[x] " } else { "[ ] " });
                }
                let mut item_rendered = String::new();
                emit_blocks(&item.blocks, &mut item_rendered);
                for (lidx, line) in item_rendered.lines().enumerate() {
                    if lidx > 0 {
                        out.push('\n');
                        if !line.is_empty() {
                            out.push_str(&indent);
                        }
                    }
                    out.push_str(line);
                }
            }
        }
        Block::Table {
            headers,
            alignments,
            rows,
        } => {
            emit_gfm_table(headers, alignments, rows, out);
        }
        Block::MathBlock { tex } => {
            out.push_str("$$\n");
            out.push_str(tex.trim());
            out.push_str("\n$$");
        }
        Block::Figure {
            src,
            alt,
            title,
            caption,
        } => {
            emit_image_markdown(src, alt, title.as_deref(), out);
            if let Some(cap) = caption {
                out.push_str("\n*");
                emit_inlines(cap, false, out);
                out.push('*');
            }
        }
        Block::DefinitionList(items) => {
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str("\n\n");
                }
                out.push_str("**");
                emit_inlines(&item.term, false, out);
                out.push_str("**");
                for def_blocks in &item.definitions {
                    let mut rendered = String::new();
                    emit_blocks(def_blocks, &mut rendered);
                    out.push('\n');
                    for (lidx, line) in rendered.lines().enumerate() {
                        if lidx == 0 {
                            out.push_str(": ");
                            out.push_str(line);
                        } else {
                            out.push('\n');
                            if !line.is_empty() {
                                out.push_str("  ");
                                out.push_str(line);
                            }
                        }
                    }
                }
            }
        }
        Block::ThematicBreak => {
            out.push_str("---");
        }
        Block::OmittedFrameNotice { origin, src } => {
            out.push_str(&format!(
                "> [Omitted cross-origin frame: `{origin}` ({src})]"
            ));
        }
    }
}

fn emit_gfm_table(
    headers: &[Vec<Inline>],
    alignments: &[TableAlign],
    rows: &[Vec<Vec<Inline>>],
    out: &mut String,
) {
    let cols = headers.len();
    if cols == 0 {
        return;
    }

    let rendered_headers: Vec<String> =
        headers.iter().map(|cell| render_table_cell(cell)).collect();
    let rendered_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let mut r: Vec<String> = row.iter().map(|c| render_table_cell(c)).collect();
            r.resize(cols, String::new());
            r
        })
        .collect();

    let mut widths = vec![3usize; cols];
    for (i, h) in rendered_headers.iter().enumerate() {
        widths[i] = widths[i].max(h.chars().count());
    }
    for row in &rendered_rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }

    // Header row
    out.push('|');
    for (i, h) in rendered_headers.iter().enumerate() {
        out.push(' ');
        out.push_str(h);
        let pad = widths[i].saturating_sub(h.chars().count());
        for _ in 0..pad {
            out.push(' ');
        }
        out.push_str(" |");
    }
    out.push('\n');

    // Separator row
    out.push('|');
    for (i, &w) in widths.iter().enumerate() {
        let align = alignments.get(i).copied().unwrap_or(TableAlign::None);
        out.push(' ');
        match align {
            TableAlign::None => {
                for _ in 0..w {
                    out.push('-');
                }
            }
            TableAlign::Left => {
                out.push(':');
                for _ in 1..w {
                    out.push('-');
                }
            }
            TableAlign::Right => {
                for _ in 1..w {
                    out.push('-');
                }
                out.push(':');
            }
            TableAlign::Center => {
                out.push(':');
                for _ in 2..w {
                    out.push('-');
                }
                out.push(':');
            }
        }
        out.push_str(" |");
    }

    // Body rows
    for row in &rendered_rows {
        out.push('\n');
        out.push('|');
        for (i, cell) in row.iter().enumerate() {
            out.push(' ');
            out.push_str(cell);
            let pad = widths[i].saturating_sub(cell.chars().count());
            for _ in 0..pad {
                out.push(' ');
            }
            out.push_str(" |");
        }
    }
}

fn render_table_cell(inlines: &[Inline]) -> String {
    let mut s = String::new();
    emit_inlines(inlines, true, &mut s);
    s.replace('\n', "<br>").trim().to_owned()
}

fn emit_inlines(inlines: &[Inline], in_table: bool, out: &mut String) {
    for inl in inlines {
        match inl {
            Inline::Text(text) => {
                out.push_str(&escape_inline_text(text, in_table));
            }
            Inline::Code(code) => {
                let mut max_run = 0usize;
                let mut cur = 0usize;
                for ch in code.chars() {
                    if ch == '`' {
                        cur += 1;
                        max_run = max_run.max(cur);
                    } else {
                        cur = 0;
                    }
                }
                let delim = "`".repeat(max_run + 1);
                let needs_pad = code.starts_with('`')
                    || code.ends_with('`')
                    || (code.starts_with(' ') && code.ends_with(' ') && !code.trim().is_empty());
                out.push_str(&delim);
                if needs_pad {
                    out.push(' ');
                }
                if in_table {
                    out.push_str(&code.replace('|', "\\|"));
                } else {
                    out.push_str(code);
                }
                if needs_pad {
                    out.push(' ');
                }
                out.push_str(&delim);
            }
            Inline::Emphasis(inner) => {
                out.push('*');
                emit_inlines(inner, in_table, out);
                out.push('*');
            }
            Inline::Strong(inner) => {
                out.push_str("**");
                emit_inlines(inner, in_table, out);
                out.push_str("**");
            }
            Inline::Strikethrough(inner) => {
                out.push_str("~~");
                emit_inlines(inner, in_table, out);
                out.push_str("~~");
            }
            Inline::Link {
                href,
                title,
                content,
            } => {
                out.push('[');
                emit_inlines(content, in_table, out);
                out.push_str("](");
                out.push_str(&escape_link_destination(href));
                if let Some(t) = title {
                    out.push_str(" \"");
                    out.push_str(&t.replace('"', "\\\""));
                    out.push('"');
                }
                out.push(')');
            }
            Inline::Image { src, alt, title } => {
                emit_image_markdown(src, alt, title.as_deref(), out);
            }
            Inline::MathInline(tex) => {
                out.push('$');
                out.push_str(tex.trim());
                out.push('$');
            }
            Inline::FootnoteRef(id) => {
                out.push_str("[^");
                out.push_str(id);
                out.push(']');
            }
            Inline::SoftBreak => out.push(' '),
            Inline::HardBreak => {
                if in_table {
                    out.push_str("<br>");
                } else {
                    out.push_str("  \n");
                }
            }
        }
    }
}

fn emit_image_markdown(src: &str, alt: &str, title: Option<&str>, out: &mut String) {
    out.push_str("![");
    out.push_str(&alt.replace('[', "\\[").replace(']', "\\]"));
    out.push_str("](");
    out.push_str(&escape_link_destination(src));
    if let Some(t) = title {
        out.push_str(" \"");
        out.push_str(&t.replace('"', "\\\""));
        out.push('"');
    }
    out.push(')');
}

fn escape_link_destination(url: &str) -> String {
    if url.contains([' ', '(', ')']) {
        format!("<{url}>")
    } else {
        url.to_owned()
    }
}

/// Chooses a backtick fence strictly longer than any internal backtick run
/// (`docs/reader.md` §2: code containing ```` ``` ```` uses ```` ```` ````).
#[must_use]
pub fn choose_code_fence(code: &str) -> String {
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for ch in code.chars() {
        if ch == '`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

/// Minimal CommonMark escaping: never over-escapes identifiers like
/// `memory_reclaim_v2` or `foo_bar_baz`, escaping only constructs CommonMark
/// would misparse (`docs/reader.md` §2).
fn escape_inline_text(text: &str, in_table: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        match ch {
            '|' if in_table => out.push_str("\\|"),
            '\\' => out.push_str("\\\\"),
            '`' => out.push_str("\\`"),
            '<' => {
                // Escape raw HTML tag lookalikes so untrusted text never injects raw HTML.
                let next = chars.get(i + 1).copied();
                if next.is_some_and(|c| c.is_ascii_alphabetic() || c == '/' || c == '!') {
                    out.push_str("\\<");
                } else {
                    out.push('<');
                }
            }
            '*' => {
                // Only escape `*` when it could open/close emphasis.
                out.push_str("\\*");
            }
            '[' | ']' => {
                out.push('\\');
                out.push(ch);
            }
            '_' => {
                // Never escape intra-word underscores (`memory_reclaim_v2`, `foo_bar`).
                let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
                let next_alnum = chars.get(i + 1).is_some_and(|c| c.is_alphanumeric());
                if prev_alnum && next_alnum {
                    out.push('_');
                } else {
                    // Only escape standalone leading/trailing underscores adjacent to word chars.
                    let touches_word = (i > 0 && chars[i - 1].is_alphanumeric())
                        || chars.get(i + 1).is_some_and(|c| c.is_alphanumeric());
                    if touches_word {
                        out.push_str("\\_");
                    } else {
                        out.push('_');
                    }
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_leading_block_marker(line: &str) -> String {
    if line.starts_with("# ")
        || line.starts_with("## ")
        || line.starts_with("### ")
        || line.starts_with("> ")
        || line.starts_with("- ")
        || line.starts_with("+ ")
    {
        format!("\\{line}")
    } else {
        line.to_owned()
    }
}
