//! Page metadata harvesting (`docs/reader.md` §2):
//! Priority order: JSON-LD (`Article`, `BlogPosting`, `TechArticle`, `NewsArticle`),
//! OpenGraph / Dublin Core / standard `<meta>` tags, `<time datetime>`,
//! `<link rel="canonical">`, `<base href>`, `<title>`, and primary `<h1>`.

use crate::ast::{DocumentMetadata, ExtractOptions};
use crate::dom::{Dom, NodeId, NodeKind};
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
    let mut meta_author: Option<String> = None;
    let mut meta_published: Option<String> = None;
    let mut link_canonical: Option<String> = None;
    let mut title_tag: Option<String> = None;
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
                            og_title = Some(content);
                        }
                    }
                    "og:site_name" => {
                        if og_site.is_none() {
                            og_site = Some(content);
                        }
                    }
                    "author" | "article:author" | "dc.creator" | "byl" => {
                        if meta_author.is_none() {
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
                if h1_text.is_none() {
                    let raw = collapse_ws(&dom.text_content(id, None));
                    let t = raw
                        .trim_end_matches(|c: char| {
                            matches!(c, '§' | '#' | '¶') || c.is_whitespace()
                        })
                        .trim()
                        .to_owned();
                    if !t.is_empty() {
                        h1_text = Some(t);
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

    // Priority order: JSON-LD > OpenGraph > H1 / cleaned <title>
    meta.title = jsonld_title
        .or(og_title)
        .or(h1_text)
        .or_else(|| title_tag.map(|t| clean_title_suffix(&t)));

    meta.author = jsonld_author.or(meta_author);
    meta.published = jsonld_published
        .or(meta_published)
        .or(time_datetime)
        .map(|d| normalize_date_str(&d));

    let raw_canonical = link_canonical.or(jsonld_canonical);
    if let Some(canon) = raw_canonical {
        if let UrlOutcome::Safe(clean) = sanitize_and_resolve_url(
            &canon,
            effective_base.as_ref(),
            options.strip_tracking_params,
        ) {
            meta.canonical_url = Some(clean);
        }
    } else if meta.url.is_some() {
        meta.canonical_url = meta.url.clone();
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

fn clean_title_suffix(title: &str) -> String {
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

fn normalize_date_str(raw: &str) -> String {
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

pub(crate) fn collapse_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = true;
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}
