//! Page metadata harvesting (`docs/reader.md` §2):
//! Priority order: JSON-LD (`Article`, `BlogPosting`, `TechArticle`, `NewsArticle`),
//! OpenGraph / Dublin Core / standard `<meta>` tags, `<time datetime>`,
//! `<link rel="canonical">`, `<base href>`, `<title>`, and primary `<h1>`.

use crate::ast::{DocumentMetadata, ExtractOptions};
use crate::dom::{Dom, NodeId, NodeKind};
use crate::prune::is_node_explicitly_hidden;
use crate::url_hygiene::{UrlOutcome, sanitize_and_resolve_url};
use url::Url;

/// Harvested metadata together with the effective resolved base URL (accounting for `<base href>`).
#[derive(Clone, Debug)]
pub struct HarvestedMetadata {
    pub metadata: DocumentMetadata,
    pub effective_base_url: Option<Url>,
}

/// Harvests structured metadata from the unpruned DOM.
#[must_use]
pub fn harvest_metadata(
    dom: &Dom,
    options: &ExtractOptions,
    initial_base: Option<&Url>,
) -> HarvestedMetadata {
    let mut meta = DocumentMetadata {
        mode: options.mode,
        saved_at: options.saved_at.clone(),
        ..DocumentMetadata::default()
    };

    if let Some(base) = initial_base {
        let cleaned_url = match sanitize_and_resolve_url(
            base.as_str(),
            Some(base),
            options.strip_tracking_params,
        ) {
            UrlOutcome::Safe(u) => u,
            _ => base.to_string(),
        };
        meta.url = Some(cleaned_url);
        if let Some(host) = base.host_str() {
            meta.site = Some(host.to_owned());
        }
    }

    let mut effective_base = initial_base.cloned();
    let mut jsonld_title: Option<String> = None;
    let mut jsonld_author: Option<String> = None;
    let mut jsonld_published: Option<String> = None;
    let mut jsonld_canonical: Option<String> = None;
    let mut jsonld_site: Option<String> = None;

    let mut og_title: Option<String> = None;
    let mut og_site: Option<String> = None;
    let mut og_url: Option<String> = None;
    let mut meta_author: Option<String> = None;
    let mut meta_published: Option<String> = None;
    let mut link_canonical: Option<String> = None;
    let mut title_tag: Option<String> = None;
    let mut first_heading_h1: Option<String> = None;
    let mut h1_text: Option<String> = None;
    let mut time_datetime: Option<String> = None;

    for idx in 0..dom.len() {
        let id = NodeId(idx);
        let NodeKind::Element(elem) = &dom.nodes[idx].kind else {
            continue;
        };
        match elem.tag.as_str() {
            "html" => {
                if meta.lang.is_none()
                    && let Some(lang) = dom.attr(id, "lang")
                {
                    let trimmed = lang.trim();
                    if !trimmed.is_empty() {
                        meta.lang = Some(trimmed.to_owned());
                    }
                }
            }
            "base" => {
                if let Some(href) = dom.attr(id, "href")
                    && let Ok(parsed) = match &effective_base {
                        Some(b) => b.join(href.trim()),
                        None => Url::parse(href.trim()),
                    }
                    && matches!(parsed.scheme(), "http" | "https")
                {
                    effective_base = Some(parsed);
                }
            }
            "title" => {
                if title_tag.is_none() {
                    let t = collapse_ws(&dom.text_content(id, None));
                    if !t.is_empty() {
                        title_tag = Some(t);
                    }
                }
            }
            "link" => {
                if link_canonical.is_none()
                    && let Some(rel) = dom.attr(id, "rel")
                    && rel
                        .split_whitespace()
                        .any(|tok| tok.eq_ignore_ascii_case("canonical"))
                    && let Some(href) = dom.attr(id, "href")
                    && let UrlOutcome::Safe(u) = sanitize_and_resolve_url(
                        href,
                        effective_base.as_ref(),
                        options.strip_tracking_params,
                    )
                {
                    link_canonical = Some(u);
                }
            }
            "meta" => {
                let key = dom
                    .attr(id, "property")
                    .or_else(|| dom.attr(id, "name"))
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let content = dom.attr(id, "content").map(collapse_ws).unwrap_or_default();
                if content.is_empty() {
                    continue;
                }
                match key.as_str() {
                    "og:title" | "twitter:title" | "dc.title" => {
                        if og_title.is_none() {
                            og_title = Some(clean_wiki_title_suffix(&content));
                        }
                    }
                    "og:site_name" => {
                        if og_site.is_none() {
                            og_site = Some(content);
                        }
                    }
                    "og:url" => {
                        if og_url.is_none() {
                            og_url = Some(content);
                        }
                    }
                    "author" | "article:author" | "dc.creator" | "byl" => {
                        // `article:author` is frequently a profile URL (Medium, Facebook);
                        // only human-readable names qualify.
                        if meta_author.is_none() && !looks_like_url(&content) {
                            meta_author = Some(content);
                        }
                    }
                    "article:published_time"
                    | "datepublished"
                    | "dc.date"
                    | "dc.date.issued"
                    | "pubdate"
                    | "date"
                        if meta_published.is_none() =>
                    {
                        meta_published = Some(content);
                    }
                    _ => {}
                }
            }
            "script" => {
                if let Some(ty) = dom.attr(id, "type")
                    && ty.trim().eq_ignore_ascii_case("application/ld+json")
                {
                    let raw = dom.text_content(id, None);
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(raw.trim()) {
                        extract_json_ld(
                            &json,
                            &mut jsonld_title,
                            &mut jsonld_author,
                            &mut jsonld_published,
                            &mut jsonld_canonical,
                            &mut jsonld_site,
                        );
                    }
                }
            }
            "h1" => {
                let is_wiki_first = dom.id_attr(id) == Some("firstHeading")
                    || dom.has_class(id, "mw-first-heading");
                if (is_wiki_first && first_heading_h1.is_none()) || h1_text.is_none() {
                    if has_hidden_ancestor_or_self(dom, id) {
                        continue;
                    }
                    let raw = collapse_ws(&collect_clean_heading_text(dom, id));
                    let t = raw
                        .trim_end_matches(|c: char| {
                            matches!(c, '§' | '#' | '¶') || c.is_whitespace()
                        })
                        .trim()
                        .to_owned();
                    if !t.is_empty() {
                        if is_wiki_first {
                            first_heading_h1 = Some(t);
                        } else if h1_text.is_none() {
                            h1_text = Some(t);
                        }
                    }
                }
            }
            "time" if time_datetime.is_none() => {
                let dt = dom
                    .attr(id, "datetime")
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
                if dt.is_some() {
                    time_datetime = dt;
                }
            }
            _ => {}
        }
    }

    // Priority order: Wikipedia #firstHeading > JSON-LD > OpenGraph > H1 / cleaned <title>.
    // MediaWiki puts Wikidata's short description in JSON-LD `headline`, so an explicit
    // `#firstHeading` / `.mw-first-heading` must win over JSON-LD.
    meta.title = first_heading_h1
        .or_else(|| jsonld_title.map(|t| clean_wiki_title_suffix(&t)))
        .or(og_title)
        .or(h1_text)
        .or_else(|| title_tag.map(|t| clean_title_suffix(&t)));

    meta.author = jsonld_author.filter(|a| !looks_like_url(a)).or(meta_author);
    meta.published = jsonld_published
        .or(meta_published)
        .or(time_datetime)
        .map(|d| normalize_date_str(&d));

    let raw_canonical = link_canonical.or(jsonld_canonical).or(og_url);
    if let Some(canon) = raw_canonical {
        if let UrlOutcome::Safe(clean) = sanitize_and_resolve_url(
            &canon,
            effective_base.as_ref(),
            options.strip_tracking_params,
        ) {
            if effective_base.is_none()
                && let Ok(parsed) = Url::parse(&clean)
                && matches!(parsed.scheme(), "http" | "https")
            {
                if meta.site.is_none()
                    && let Some(host) = parsed.host_str()
                {
                    meta.site = Some(host.to_owned());
                }
                effective_base = Some(parsed);
            }
            if meta.url.is_none() {
                meta.url = Some(clean.clone());
            }
            meta.canonical_url = Some(clean);
        }
    } else if meta.url.is_some() {
        meta.canonical_url = meta.url.clone();
    }

    // Strip `| VRT NWS Nieuws`, `- Ars Technica`, `| by Author | Medium` publisher suffixes
    // that sites bake into `og:title` / JSON-LD `headline`.
    if let Some(title) = meta.title.take() {
        let mut site_names: Vec<&str> = Vec::new();
        site_names.extend(jsonld_site.as_deref());
        site_names.extend(og_site.as_deref());
        let host_label = meta
            .site
            .as_deref()
            .and_then(registrable_label)
            .map(str::to_owned);
        site_names.extend(host_label.as_deref());
        meta.title = Some(strip_site_suffix(
            &title,
            &site_names,
            meta.author.as_deref(),
        ));
    }

    if let Some(site) = jsonld_site.or(og_site) {
        meta.site = Some(site);
    }

    HarvestedMetadata {
        metadata: meta,
        effective_base_url: effective_base,
    }
}

fn extract_json_ld(
    val: &serde_json::Value,
    title: &mut Option<String>,
    author: &mut Option<String>,
    published: &mut Option<String>,
    canonical: &mut Option<String>,
    site: &mut Option<String>,
) {
    match val {
        serde_json::Value::Array(items) => {
            for item in items {
                extract_json_ld(item, title, author, published, canonical, site);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(graph) = map.get("@graph") {
                extract_json_ld(graph, title, author, published, canonical, site);
            }
            let is_article_like = map.get("@type").is_some_and(is_article_jsonld_type);
            if !is_article_like {
                return;
            }
            if title.is_none() {
                *title = map
                    .get("headline")
                    .or_else(|| map.get("name"))
                    .and_then(|v| v.as_str())
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
            if author.is_none() {
                *author = map.get("author").and_then(extract_jsonld_author);
            }
            if published.is_none() {
                *published = map
                    .get("datePublished")
                    .or_else(|| map.get("dateCreated"))
                    .and_then(|v| v.as_str())
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
            if canonical.is_none() {
                *canonical = map
                    .get("mainEntityOfPage")
                    .and_then(|v| {
                        v.as_str()
                            .or_else(|| v.get("@id").and_then(|id| id.as_str()))
                    })
                    .or_else(|| map.get("url").and_then(|v| v.as_str()))
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
            if site.is_none() {
                *site = map
                    .get("publisher")
                    .and_then(|p| p.get("name"))
                    .and_then(|v| v.as_str())
                    .map(collapse_ws)
                    .filter(|s| !s.is_empty());
            }
        }
        _ => {}
    }
}

fn is_article_jsonld_type(ty: &serde_json::Value) -> bool {
    const ARTICLE_TYPES: &[&str] = &[
        "Article",
        "BlogPosting",
        "TechArticle",
        "NewsArticle",
        "ScholarlyArticle",
        "Report",
        "DiscussionForumPosting",
        "SocialMediaPosting",
        "LiveBlogPosting",
        "ReportageNewsArticle",
        "AnalysisNewsArticle",
        "OpinionNewsArticle",
        "BackgroundNewsArticle",
        "WebPage",
    ];
    match ty {
        serde_json::Value::String(s) => ARTICLE_TYPES.contains(&s.as_str()),
        serde_json::Value::Array(arr) => arr.iter().any(is_article_jsonld_type),
        _ => false,
    }
}

fn extract_jsonld_author(val: &serde_json::Value) -> Option<String> {
    match val {
        serde_json::Value::String(s) => {
            let t = collapse_ws(s);
            (!t.is_empty()).then_some(t)
        }
        serde_json::Value::Object(map) => map
            .get("name")
            .and_then(|v| v.as_str())
            .map(collapse_ws)
            .filter(|s| !s.is_empty()),
        serde_json::Value::Array(items) => {
            let names: Vec<String> = items.iter().filter_map(extract_jsonld_author).collect();
            (!names.is_empty()).then(|| names.join(", "))
        }
        _ => None,
    }
}

fn has_hidden_ancestor_or_self(dom: &Dom, id: NodeId) -> bool {
    let mut cur = Some(id);
    while let Some(n) = cur {
        if is_node_explicitly_hidden(dom, n) {
            return true;
        }
        cur = dom.parent(n);
    }
    false
}

fn collect_clean_heading_text(dom: &Dom, root: NodeId) -> String {
    let mut out = String::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if id != root
            && (is_node_explicitly_hidden(dom, id)
                || dom.has_class(id, "mw-editsection")
                || dom.has_class(id, "mw-editsection-bracket")
                || dom.has_class(id, "headerlink")
                || dom.has_class(id, "anchor"))
        {
            continue;
        }
        match &dom.nodes[id.0].kind {
            NodeKind::Text(t) => out.push_str(t),
            NodeKind::Element(_) => {
                for &child in dom.children(id).iter().rev() {
                    stack.push(child);
                }
            }
            _ => {}
        }
    }
    out
}

fn looks_like_url(raw: &str) -> bool {
    let t = raw.trim().to_ascii_lowercase();
    t.starts_with("http://") || t.starts_with("https://") || t.starts_with("www.")
}

/// `www.vrt.be` -> `vrt`, `arstechnica.com` -> `arstechnica`, `x.medium.com` -> `medium`.
fn registrable_label(host: &str) -> Option<&str> {
    let mut labels: Vec<&str> = host.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() < 2 {
        return None;
    }
    labels.pop();
    labels.pop().filter(|l| l.len() >= 3)
}

fn alnum_key(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Repeatedly strips trailing ` | Site`, ` - Site`, ` — Site` and ` | by Author` segments
/// whose text matches a known publisher / host name (never the main title itself).
fn strip_site_suffix(title: &str, site_names: &[&str], author: Option<&str>) -> String {
    let site_keys: Vec<String> = site_names
        .iter()
        .map(|s| alnum_key(s))
        .filter(|k| k.len() >= 3)
        .collect();
    let author_key = author.map(alnum_key).filter(|k| k.len() >= 3);
    let mut current = title.trim().to_owned();
    for _ in 0..3 {
        let mut stripped = false;
        for sep in [" | ", " — ", " – ", " - ", " · "] {
            let Some((head, tail)) = current.rsplit_once(sep) else {
                continue;
            };
            let head = head.trim();
            if head.chars().count() < 8 || tail.split_whitespace().count() > 6 {
                continue;
            }
            let tail_key = alnum_key(tail);
            if tail_key.is_empty() {
                continue;
            }
            let is_site = site_keys
                .iter()
                .any(|k| tail_key.contains(k.as_str()) || k.contains(tail_key.as_str()));
            let lower_tail = tail.trim().to_lowercase();
            let is_byline = lower_tail.starts_with("by ")
                && (author_key.as_deref().is_some_and(|a| tail_key.contains(a))
                    || tail.split_whitespace().count() <= 4);
            if is_site || is_byline {
                current = head.to_owned();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }
    current
}

fn clean_wiki_title_suffix(title: &str) -> String {
    for suffix in [
        " - Wikipedia",
        " — Wikipedia",
        " – Wikipedia",
        " - Wiktionary",
        " - Wikimedia Commons",
        " - Wikibooks",
        " - Wikisource",
    ] {
        if let Some(stripped) = title.strip_suffix(suffix) {
            let trimmed = stripped.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    title.to_owned()
}

fn clean_title_suffix(title: &str) -> String {
    let wiki_cleaned = clean_wiki_title_suffix(title);
    if wiki_cleaned != title {
        return wiki_cleaned;
    }
    for sep in [" | ", " — ", " – ", " - "] {
        if let Some((head, tail)) = title.rsplit_once(sep)
            && head.chars().count() >= 12
            && tail.chars().count() <= 35
        {
            return head.trim().to_owned();
        }
    }
    title.to_owned()
}

pub(crate) fn normalize_date_str(raw: &str) -> String {
    let trimmed = raw.trim();
    // Preserve full ISO timestamp or clean YYYY-MM-DD date.
    if trimmed.len() >= 10
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && trimmed[..4].chars().all(|c| c.is_ascii_digit())
    {
        if trimmed.len() == 10 {
            return trimmed.to_owned();
        }
        if trimmed.as_bytes()[10] == b'T' {
            return trimmed[..10].to_owned();
        }
    }
    trimmed.to_owned()
}

/// Returns `true` for noisy zero-width, soft-hyphen, BOM, and bidirectional
/// formatting characters that should be stripped from extracted prose.
#[inline]
pub(crate) fn is_noisy_invisible_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00AD}' // SOFT HYPHEN
            | '\u{180E}' // MONGOLIAN VOWEL SEPARATOR
            | '\u{200B}' // ZERO WIDTH SPACE
            | '\u{200C}' // ZERO WIDTH NON-JOINER
            | '\u{200E}' // LEFT-TO-RIGHT MARK
            | '\u{200F}' // RIGHT-TO-LEFT MARK
            | '\u{202A}'..='\u{202E}' // BIDI OVERRIDE / EMBEDDING
            | '\u{2060}' // WORD JOINER
            | '\u{2061}'..='\u{2064}' // INVISIBLE MATH OPERATORS
            | '\u{2066}'..='\u{2069}' // BIDI ISOLATES
            | '\u{FEFF}' // BOM / ZERO WIDTH NO-BREAK SPACE
    )
}

/// Strips noisy invisible / zero-width characters (preserving ZWJ only inside
/// non-ASCII sequences such as emoji) and collapses whitespace runs into single ASCII spaces.
pub(crate) fn strip_invisible_and_collapse(input: &str, trim_edges: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = false;
    let mut prev_non_ascii = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if is_noisy_invisible_char(ch) {
            continue;
        }
        if ch == '\u{200D}' {
            let next_non_ascii = chars.peek().is_some_and(|c| !c.is_ascii());
            if prev_non_ascii && next_non_ascii {
                out.push(ch);
            }
            continue;
        }
        if ch.is_whitespace() {
            if !in_ws && (!trim_edges || !out.is_empty()) {
                out.push(' ');
            }
            in_ws = true;
            prev_non_ascii = false;
        } else {
            out.push(ch);
            in_ws = false;
            prev_non_ascii = !ch.is_ascii();
        }
    }
    if trim_edges && out.ends_with(' ') {
        out.pop();
    }
    out
}

pub(crate) fn collapse_ws(input: &str) -> String {
    strip_invisible_and_collapse(input, true)
}
