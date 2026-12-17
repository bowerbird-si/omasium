//! URL cleaning, canonicalization, path-tag normalization, and filesystem
//! path helpers shared across Saved Bookmarks and the Reading List.

use crate::error::LibraryError;
use omasium_extract::url_hygiene::{has_dangerous_scheme, strip_tracking_query_params};
use std::path::PathBuf;
use url::Url;

/// Extra tracking query parameters stripped in addition to `omasium-extract`'s list.
const EXTRA_TRACKING_PARAMS: &[&str] = &[
    "_ga",
    "_gl",
    "ck_subscriber_id",
    "fb_action_ids",
    "fb_action_types",
    "fb_source",
    "li_fat_id",
    "oly_anon_id",
    "oly_enc_id",
    "s_cid",
    "scid",
    "ttclid",
    "twclid",
];

fn is_extra_tracking_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("hsa_")
        || lower.starts_with("mtm_")
        || lower.starts_with("pk_")
        || lower.starts_with("wt.")
        || EXTRA_TRACKING_PARAMS.contains(&lower.as_str())
}

/// Validate and clean an `http`/`https` bookmark or article URL for display/storage.
///
/// - Rejects empty strings, dangerous schemes (`javascript:`, `data:`, `vbscript:`,
///   `file:`, `blob:`), and non-`http`/`https` schemes (e.g., `place:`, `chrome:`).
/// - Strips embedded credentials (userinfo) and trailing FQDN dot on the host.
/// - Optionally strips known tracking query parameters (`utm_*`, `fbclid`, `gclid`, etc.).
/// - Preserves any non-empty URL fragment (`#section`) on the cleaned URL.
pub fn clean_url(raw_url: &str, strip_tracking: bool) -> Result<String, LibraryError> {
    let mut parsed = parse_http_url(raw_url)?;
    if strip_tracking {
        strip_all_tracking_params(&mut parsed, false);
    }
    Ok(parsed.to_string())
}

/// Produce a deterministic canonical URL for deduplication and indexing.
///
/// Strips userinfo, URL fragments, and all known tracking query parameters,
/// sorts remaining query parameters deterministically, and normalizes non-root
/// trailing slashes (`/docs/` -> `/docs`).
pub fn canonicalize_url(raw_url: &str) -> Result<String, LibraryError> {
    let mut parsed = parse_http_url(raw_url)?;
    parsed.set_fragment(None);
    strip_all_tracking_params(&mut parsed, true);

    let path = parsed.path().to_owned();
    if path.len() > 1 && path.ends_with('/') {
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            parsed.set_path("/");
        } else {
            parsed.set_path(trimmed);
        }
    }

    Ok(parsed.to_string())
}

fn parse_http_url(raw_url: &str) -> Result<Url, LibraryError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(LibraryError::InvalidUrl {
            url: raw_url.to_owned(),
            reason: "URL cannot be empty".to_owned(),
        });
    }
    if has_dangerous_scheme(trimmed) {
        return Err(LibraryError::BlockedUrlScheme {
            url: trimmed.to_owned(),
        });
    }

    let mut parsed = Url::parse(trimmed).map_err(|err| LibraryError::InvalidUrl {
        url: trimmed.to_owned(),
        reason: err.to_string(),
    })?;

    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(LibraryError::BlockedUrlScheme {
            url: trimmed.to_owned(),
        });
    }
    if parsed.host_str().is_none() {
        return Err(LibraryError::InvalidUrl {
            url: trimmed.to_owned(),
            reason: "URL must include a host".to_owned(),
        });
    }

    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);

    if let Some(host) = parsed.host_str().map(str::to_owned) {
        let stripped = host.trim_end_matches('.');
        if !stripped.is_empty() && stripped != host {
            let _ = parsed.set_host(Some(stripped));
        }
    }

    Ok(parsed)
}

fn strip_all_tracking_params(url: &mut Url, sort_remaining: bool) {
    strip_tracking_query_params(url);
    if url.query().is_none() {
        return;
    }
    let mut kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_extra_tracking_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        if sort_remaining {
            kept.sort();
        }
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in kept {
            serializer.append_pair(&k, &v);
        }
        let encoded = serializer.finish();
        url.set_query(Some(&encoded));
    }
}

/// Extract normalized host name from a URL, or empty string if unparseable.
#[must_use]
pub fn extract_host(raw_url: &str) -> String {
    Url::parse(raw_url.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Expand leading `~` or `~/` against `$HOME`.
#[must_use]
pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

/// Convert an arbitrary label or title into a safe lowercase ASCII slug.
#[must_use]
pub fn slugify(raw: &str, max_len: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_len));
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if out.len() >= max_len {
                break;
            }
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() && out.len() < max_len {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Normalize a single path segment for flattened bookmark path tags (`dev`, `wayland`, `gpui`).
#[must_use]
pub fn normalize_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch == '/' || ch == '\\' || ch == ',' || ch.is_whitespace() || ch.is_control() {
            if !prev_dash && !out.is_empty() {
                out.push('-');
                prev_dash = true;
            }
        } else if ch.is_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Build a canonical flattened path tag from folder hierarchy segments
/// (e.g. `["Dev", "Wayland"]` -> `"dev/wayland"`, `["Rust", "GPUI"]` -> `"rust/gpui"`).
#[must_use]
pub fn normalize_path_tag(segments: &[String]) -> String {
    segments
        .iter()
        .map(|s| normalize_path_segment(s))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Normalize a user-supplied slash-separated path string (e.g. `"Dev / Wayland/"` -> `"dev/wayland"`).
#[must_use]
pub fn normalize_path_tag_str(raw: &str) -> String {
    raw.split('/')
        .map(normalize_path_segment)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Estimate reading time in minutes at 220 words/minute (matching `omasium-extract`).
#[must_use]
pub fn estimate_reading_minutes(word_count: u32) -> u32 {
    if word_count == 0 {
        0
    } else {
        word_count.div_ceil(220)
    }
}
