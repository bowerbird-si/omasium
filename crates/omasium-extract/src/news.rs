//! Shared route classification for live styling and article extraction.
use crate::dom::{Dom, NodeId};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewsPage {
    Front,
    Article,
}

fn digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn news_page(url: &Url) -> Option<NewsPage> {
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let host = url.host_str()?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    let path = url.path().trim_end_matches('/');
    let front = match host {
        "vrt.be" => {
            matches!(
                path,
                "/vrtnws/nl" | "/vrtnws/fr" | "/vrtnws/en" | "/vrtnws/de"
            ) || matches!(
                path.strip_prefix('/')
                    .map(|p| p.split('/').collect::<Vec<_>>())
                    .as_deref(),
                Some([
                    "vrtnws",
                    "nl" | "fr" | "en" | "de",
                    "net-binnen" | "regio" | "rubrieken" | "thema" | "dossiers" | "kort" | "tag",
                    ..
                ])
            )
        }
        "bbc.com" | "bbc.co.uk" => path == "/news",
        "theguardian.com" => matches!(path, "/international" | "/uk" | "/us" | "/au" | "/europe"),
        "tijd.be" | "lecho.be" | "hln.be" | "demorgen.be" | "nos.nl" | "nu.nl" | "tweakers.net" => {
            path.is_empty()
        }
        _ => return None,
    };
    if front {
        return Some(NewsPage::Front);
    }
    let parts: Vec<_> = path.strip_prefix('/')?.split('/').collect();
    if parts.iter().any(|s| s.is_empty()) {
        return None;
    }
    let article = match (host, parts.as_slice()) {
        ("vrt.be", ["vrtnws", "nl" | "fr" | "en" | "de", year, month, day, _]) => {
            digits(year, 4) && digits(month, 2) && digits(day, 2)
        }
        ("tijd.be" | "lecho.be", [_, _, .., id]) => {
            id.strip_suffix(".html").is_some_and(|s| digits(s, 8))
        }
        ("hln.be" | "demorgen.be", [section, slug]) => {
            *section != "dossier"
                && !slug.starts_with("live-")
                && slug.rsplit_once('~').is_some_and(|(_, id)| {
                    id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())
                })
        }
        ("nos.nl", ["artikel", slug]) => slug.split_once('-').is_some_and(|(id, _)| digits(id, 7)),
        ("nu.nl", [section, id, slug]) => {
            *section != "liveblog" && digits(id, 7) && slug.ends_with(".html")
        }
        ("tweakers.net", ["nieuws" | "reviews", id, slug]) => {
            (4..=7).contains(&id.len()) && digits(id, id.len()) && slug.ends_with(".html")
        }
        ("bbc.com" | "bbc.co.uk", ["news", "articles", id]) => {
            id.len() >= 8 && id.bytes().all(|c| c.is_ascii_alphanumeric())
        }
        ("theguardian.com", [.., year, month, day, _]) => {
            digits(year, 4)
                && matches!(
                    *month,
                    "jan"
                        | "feb"
                        | "mar"
                        | "apr"
                        | "may"
                        | "jun"
                        | "jul"
                        | "aug"
                        | "sep"
                        | "oct"
                        | "nov"
                        | "dec"
                )
                && digits(day, 2)
                && !parts.contains(&"live")
        }
        _ => false,
    };
    article.then_some(NewsPage::Article)
}

// Prefer the story containing the headline over a longer recommendation feed.
// NOS and Tweakers use a main column without an article element.
pub(crate) fn story_root(dom: &Dom, pruned: &[bool]) -> Option<NodeId> {
    for (idx, &removed) in pruned.iter().enumerate() {
        let mut id = NodeId(idx);
        if dom.tag(id) != Some("h1") || removed {
            continue;
        }
        let mut column = None;
        while let Some(parent) = dom.parent(id) {
            if pruned[parent.0] {
                column = None;
                break;
            }
            if dom.tag(parent) == Some("article")
                || dom.has_class(parent, "articleColumn")
                || (dom.tag(parent) == Some("main") && column.is_none())
            {
                column = Some(parent);
            }
            id = parent;
        }
        if column.is_some() {
            return column;
        }
    }
    None
}
