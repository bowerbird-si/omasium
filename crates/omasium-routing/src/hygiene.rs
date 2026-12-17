//! Stage 1: URL hygiene & redirect bounce unwrapping (`docs/routing-peek.md` §3,
//! `docs/shield.md` §2, `BWB-1680`).
//!
//! Runs BEFORE OAuth detection and Site Routing Rule matching so wrapped Slack,
//! Outlook SafeLinks, Facebook, and Reddit links unwrap cleanly and strip
//! tracking parameters (`utm_*`, `fbclid`, `gclid`, `msclkid`, etc.).

use crate::error::RoutingError;
use omasium_extract::url_hygiene::has_dangerous_scheme;
use serde::{Deserialize, Serialize};
use url::Url;

/// Maximum iterative bounce-wrapper hops unwrapped to prevent redirect loops.
pub const MAX_UNWRAP_HOPS: usize = 5;

/// Curated tracking query parameters stripped during Stage 1 hygiene.
const EXACT_TRACKING_PARAMS: &[&str] = &[
    "fbclid",
    "gclid",
    "dclid",
    "gbraid",
    "wbraid",
    "msclkid",
    "mc_cid",
    "mc_eid",
    "yclid",
    "_hsenc",
    "_hsmi",
    "igshid",
    "si",
    "ref_src",
    "ref_url",
    "spm",
    "mkt_tok",
    "vero_id",
    "_ga",
    "_gl",
    "twclid",
    "ttclid",
    "li_fat_id",
    "s_cid",
    "scid",
    "ck_subscriber_id",
    "fb_action_ids",
    "fb_action_types",
    "fb_source",
    "oly_anon_id",
    "oly_enc_id",
];

/// Returns `true` if `name` is a known tracking/campaign query parameter.
#[must_use]
pub fn is_tracking_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("utm_")
        || lower.starts_with("mc_")
        || lower.starts_with("hsa_")
        || lower.starts_with("mtm_")
        || lower.starts_with("pk_")
        || lower.starts_with("wt.")
        || EXACT_TRACKING_PARAMS.contains(&lower.as_str())
}

/// Record of a single unwrapped redirect bounce wrapper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BounceUnwrapStep {
    pub wrapper_host: String,
    pub query_param: String,
    pub extracted_url: String,
}

/// Structured output of Stage 1 URL Hygiene & Bounce Unwrap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HygieneResult {
    pub original_url: String,
    pub cleaned_url: String,
    pub scheme: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unwrapped_hops: Vec<BounceUnwrapStep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stripped_params: Vec<String>,
}

/// Run Stage 1 URL Hygiene & Bounce Unwrap on `raw_url`.
///
/// 1. Validates scheme safety (rejects `javascript:`, `vbscript:`, `data:`, `blob:`, `file:`).
/// 2. Iteratively unwraps known redirect wrappers (`l.facebook.com`, `out.reddit.com`,
///    `*.safelinks.protection.outlook.com`, `slack-redir.net`, `l.instagram.com`,
///    `google.com/url`, `links.duckduckgo.com`, `t.umblr.com`).
/// 3. Strips known tracking query parameters (`utm_*`, `fbclid`, `gclid`, `msclkid`, etc.)
///    and normalizes host trailing dot.
pub fn run_stage1_hygiene(raw_url: &str) -> Result<HygieneResult, RoutingError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(RoutingError::InvalidUrl {
            url: raw_url.to_owned(),
            reason: "URL cannot be empty".to_owned(),
        });
    }
    if has_dangerous_scheme(trimmed) {
        return Err(RoutingError::BlockedUrlScheme {
            url: trimmed.to_owned(),
        });
    }

    let mut current = Url::parse(trimmed).map_err(|err| RoutingError::InvalidUrl {
        url: trimmed.to_owned(),
        reason: err.to_string(),
    })?;

    validate_url_scheme(&current, trimmed)?;

    let mut unwrapped_hops = Vec::new();
    for _ in 0..MAX_UNWRAP_HOPS {
        if !matches!(current.scheme(), "http" | "https") {
            break;
        }
        let Some((wrapper_host, query_param, next_url)) = try_unwrap_bounce(&current)? else {
            break;
        };
        unwrapped_hops.push(BounceUnwrapStep {
            wrapper_host,
            query_param,
            extracted_url: next_url.to_string(),
        });
        current = next_url;
    }

    // Normalize trailing FQDN dot on host (e.g. `github.com.` -> `github.com`).
    if matches!(current.scheme(), "http" | "https")
        && let Some(host) = current.host_str().map(str::to_owned)
    {
        let stripped = host.trim_end_matches('.');
        if !stripped.is_empty() && stripped != host {
            let _ = current.set_host(Some(stripped));
        }
    }

    // Strip tracking query parameters on http/https URLs.
    let mut stripped_params = Vec::new();
    if matches!(current.scheme(), "http" | "https") && current.query().is_some() {
        let mut kept: Vec<(String, String)> = Vec::new();
        for (k, v) in current.query_pairs() {
            if is_tracking_param(&k) {
                stripped_params.push(k.into_owned());
            } else {
                kept.push((k.into_owned(), v.into_owned()));
            }
        }
        if !stripped_params.is_empty() {
            if kept.is_empty() {
                current.set_query(None);
            } else {
                let mut serializer = url::form_urlencoded::Serializer::new(String::new());
                for (k, v) in kept {
                    serializer.append_pair(&k, &v);
                }
                let encoded = serializer.finish();
                current.set_query(Some(&encoded));
            }
        }
    }

    let scheme = current.scheme().to_ascii_lowercase();
    let host = current.host_str().map(|h| h.to_ascii_lowercase());
    let path = current.path().to_owned();
    let cleaned_url = current.to_string();

    Ok(HygieneResult {
        original_url: trimmed.to_owned(),
        cleaned_url,
        scheme,
        host,
        path,
        unwrapped_hops,
        stripped_params,
    })
}

fn validate_url_scheme(url: &Url, raw: &str) -> Result<(), RoutingError> {
    match url.scheme() {
        "javascript" | "vbscript" | "data" | "blob" | "file" | "livescript" | "mocha" => {
            Err(RoutingError::BlockedUrlScheme {
                url: raw.to_owned(),
            })
        }
        _ => Ok(()),
    }
}

/// Attempt to unwrap a single known bounce redirect URL.
fn try_unwrap_bounce(url: &Url) -> Result<Option<(String, String, Url)>, RoutingError> {
    let Some(host_raw) = url.host_str() else {
        return Ok(None);
    };
    let host = host_raw.trim_end_matches('.').to_ascii_lowercase();
    let path = url.path();

    let candidate_params: &[&str] = if matches!(
        host.as_str(),
        "l.facebook.com" | "lm.facebook.com" | "m.facebook.com" | "l.instagram.com"
    ) {
        &["u"]
    } else if host == "out.reddit.com"
        || host == "safelinks.protection.outlook.com"
        || host.ends_with(".safelinks.protection.outlook.com")
        || host == "slack-redir.net"
        || host.ends_with(".slack-redir.net")
    {
        &["url"]
    } else if (host == "google.com" || host == "www.google.com")
        && (path == "/url" || path == "/url/")
    {
        &["q", "url"]
    } else if host == "links.duckduckgo.com" {
        &["uddg"]
    } else if host == "t.umblr.com" {
        &["z"]
    } else {
        return Ok(None);
    };

    for &param_name in candidate_params {
        for (k, v) in url.query_pairs() {
            if !k.eq_ignore_ascii_case(param_name) {
                continue;
            }
            let raw_target = v.trim();
            if raw_target.is_empty() {
                continue;
            }

            // Support rare double-encoded safelink destinations (`https%3A%2F%2F...`).
            let decoded_candidate = if !raw_target.contains("://")
                && (raw_target.to_ascii_lowercase().starts_with("http%3a%2f%2f")
                    || raw_target
                        .to_ascii_lowercase()
                        .starts_with("https%3a%2f%2f"))
            {
                percent_decode_once(raw_target)
            } else {
                raw_target.to_owned()
            };

            if has_dangerous_scheme(&decoded_candidate) {
                return Err(RoutingError::BlockedUrlScheme {
                    url: decoded_candidate,
                });
            }

            if let Ok(parsed) = Url::parse(&decoded_candidate)
                && matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some()
            {
                return Ok(Some((host, param_name.to_owned(), parsed)));
            }
        }
    }

    Ok(None)
}

fn percent_decode_once(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
