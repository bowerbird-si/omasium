//! URL resolution, scheme sanitization (`javascript:`/`data:` blocking),
//! `srcset` selection, cross-origin iframe detection, and tracking-parameter hygiene.

use url::Url;

/// Result of resolving and sanitizing a link or image URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UrlOutcome {
    /// Clean, safe URL ready for emission.
    Safe(String),
    /// Dangerous scheme (`javascript:`, `data:`, `vbscript:`, `blob:`, `file:`) blocked.
    BlockedScheme,
    /// Empty or unparseable URL.
    Empty,
}

/// Known tracking query parameters stripped when `strip_tracking_params = true`
/// (`docs/reader.md` §2 & `docs/shield.md` §2).
const EXACT_TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "gbraid", "wbraid", "msclkid", "mc_cid", "mc_eid", "yclid",
    "_hsenc", "_hsmi", "igshid", "si", "ref_src", "ref_url", "spm", "mkt_tok", "vero_id",
];

fn is_tracking_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("utm_")
        || lower.starts_with("mc_")
        || EXACT_TRACKING_PARAMS.contains(&lower.as_str())
}

/// Checks whether a raw URL string uses a dangerous or executable scheme,
/// defending against leading whitespace / ASCII control-character obfuscation
/// (e.g. `"  java\tscript:alert(1)"` or `"DATA:text/html,..."`).
#[must_use]
pub fn has_dangerous_scheme(raw: &str) -> bool {
    // Strip ASCII whitespace and control characters before inspecting scheme prefix,
    // matching WHATWG URL parser pre-processing.
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_ascii_whitespace())
        .take(24)
        .collect();
    let lower = cleaned.to_ascii_lowercase();
    if let Some((scheme, _)) = lower.split_once(':') {
        return matches!(
            scheme,
            "javascript" | "vbscript" | "data" | "blob" | "file" | "livescript" | "mocha"
        );
    }
    false
}

/// Resolves a relative URL against `base`, sanitizes dangerous schemes, and
/// optionally removes tracking query parameters.
#[must_use]
pub fn sanitize_and_resolve_url(raw: &str, base: Option<&Url>, strip_tracking: bool) -> UrlOutcome {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return UrlOutcome::Empty;
    }

    if has_dangerous_scheme(trimmed) {
        return UrlOutcome::BlockedScheme;
    }

    // Resolve intra-document fragment anchors against `base` when available so
    // Reader Mode and Markdown outputs always have fully-qualified link targets.
    if trimmed.starts_with('#') {
        if let Some(b) = base
            && let Ok(mut joined) = b.join(trimmed)
        {
            if strip_tracking && matches!(joined.scheme(), "http" | "https") {
                strip_tracking_query_params(&mut joined);
            }
            return UrlOutcome::Safe(joined.to_string());
        }
        return UrlOutcome::Safe(trimmed.to_owned());
    }

    // Resolve protocol-relative URLs (`//upload.wikimedia.org/...`) cleanly against `base`,
    // defaulting to `https:` when no HTTP(S) base URL is present.
    let parsed = if trimmed.starts_with("//") {
        base.filter(|b| matches!(b.scheme(), "http" | "https"))
            .and_then(|b| b.join(trimmed).ok())
            .or_else(|| Url::parse(&format!("https:{trimmed}")).ok())
    } else {
        match Url::parse(trimmed) {
            Ok(u) => Some(u),
            Err(_) => base.and_then(|b| b.join(trimmed).ok()),
        }
    };

    match parsed {
        Some(mut url) => {
            match url.scheme() {
                "http" | "https" | "mailto" | "tel" | "irc" | "ircs" => {}
                "javascript" | "vbscript" | "data" | "blob" | "file" => {
                    return UrlOutcome::BlockedScheme;
                }
                _ => return UrlOutcome::BlockedScheme,
            }
            if strip_tracking && matches!(url.scheme(), "http" | "https") {
                strip_tracking_query_params(&mut url);
            }
            UrlOutcome::Safe(url.to_string())
        }
        None => {
            // No base URL available for a relative path; keep if it has no colon before first slash
            // (so it cannot sneak in an unrecognized scheme).
            let before_slash = trimmed.split('/').next().unwrap_or(trimmed);
            if before_slash.contains(':') {
                UrlOutcome::BlockedScheme
            } else {
                UrlOutcome::Safe(trimmed.to_owned())
            }
        }
    }
}

/// Strips tracking parameters from an `http`/`https` URL in place.
pub fn strip_tracking_query_params(url: &mut Url) {
    if url.query().is_none() {
        return;
    }
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_tracking_param(k))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    if kept.is_empty() {
        url.set_query(None);
    } else {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in kept {
            serializer.append_pair(&k, &v);
        }
        let finished = serializer.finish();
        url.set_query(Some(&finished));
    }
}

/// Picks the best safe candidate URL from `data-src`, `srcset`, and `src`.
#[must_use]
pub fn pick_best_image_src(
    src: Option<&str>,
    srcset: Option<&str>,
    data_src: Option<&str>,
    base: Option<&Url>,
    strip_tracking: bool,
) -> UrlOutcome {
    // 1. Check srcset for the highest-resolution safe candidate.
    if let Some(ss) = srcset
        && let Some(best_raw) = parse_best_srcset_candidate(ss)
    {
        let out = sanitize_and_resolve_url(best_raw, base, strip_tracking);
        if matches!(out, UrlOutcome::Safe(_)) {
            return out;
        }
    }

    // 2. Prefer lazy-loaded `data-src` when `src` is absent, a placeholder `data:` URI, or a
    //    low-quality progressive / blur-up preview (`/freeze/`, `q=20`, `blur`, `lqip`).
    let src_is_placeholder = src.is_none_or(|s| {
        let t = s.trim();
        let lower = t.to_ascii_lowercase();
        t.is_empty()
            || has_dangerous_scheme(t)
            || lower.contains("spacer.gif")
            || lower.contains("blank.gif")
            || lower.contains("transparent.gif")
            || lower.contains("1x1.gif")
            || lower.contains("1x1.png")
            || lower.contains("placeholder.")
            || lower.contains("/freeze/")
            || lower.contains("q=20")
            || lower.contains("lqip")
            || lower.contains("blur")
    });
    if src_is_placeholder && let Some(ds) = data_src {
        let out = sanitize_and_resolve_url(ds, base, strip_tracking);
        if matches!(out, UrlOutcome::Safe(_)) {
            return out;
        }
    }

    // 3. Fall back to `src`.
    if let Some(s) = src {
        return sanitize_and_resolve_url(s, base, strip_tracking);
    }

    if let Some(ds) = data_src {
        return sanitize_and_resolve_url(ds, base, strip_tracking);
    }

    UrlOutcome::Empty
}

/// HTML5-compliant `srcset` candidate parser (`WHATWG §4.8.4.2.1`) that handles
/// commas embedded inside Wikimedia / Cloudinary / Imgix URLs cleanly.
fn parse_best_srcset_candidate(srcset: &str) -> Option<&str> {
    let mut best: Option<(&str, f64)> = None;
    let bytes = srcset.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Skip leading whitespace and stray commas.
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }

        // Collect URL up to first ASCII whitespace.
        let url_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut url_end = i;

        // If the URL token ends with ',', it has no descriptor; strip trailing commas.
        // Otherwise consume the descriptor up to the next top-level ','.
        let (url_part, desc_str) = if url_end > url_start && bytes[url_end - 1] == b',' {
            while url_end > url_start && bytes[url_end - 1] == b',' {
                url_end -= 1;
            }
            (&srcset[url_start..url_end], "")
        } else {
            let url_slice = &srcset[url_start..url_end];
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let desc_start = i;
            let mut in_parens = false;
            while i < len {
                match bytes[i] {
                    b'(' => in_parens = true,
                    b')' => in_parens = false,
                    b',' if !in_parens => break,
                    _ => {}
                }
                i += 1;
            }
            let desc_slice = srcset[desc_start..i].trim();
            if i < len && bytes[i] == b',' {
                i += 1;
            }
            (url_slice, desc_slice)
        };

        if url_part.is_empty() || has_dangerous_scheme(url_part) {
            continue;
        }

        let weight = match desc_str.split_whitespace().next() {
            Some(desc) if desc.ends_with('w') => {
                desc[..desc.len() - 1].parse::<f64>().unwrap_or(1.0)
            }
            Some(desc) if desc.ends_with('x') => {
                desc[..desc.len() - 1].parse::<f64>().unwrap_or(1.0) * 1000.0
            }
            _ => 1.0,
        };
        if best.is_none_or(|(_, best_w)| weight > best_w) {
            best = Some((url_part, weight));
        }
    }

    best.map(|(u, _)| u)
}

/// Checks if a frame's resolved `src` is cross-origin with respect to `base`.
///
/// Returns `Some((origin_string, resolved_src))` when cross-origin.
#[must_use]
pub fn detect_cross_origin_frame(frame_src: &str, base: Option<&Url>) -> Option<(String, String)> {
    let trimmed = frame_src.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank") {
        return None;
    }
    if has_dangerous_scheme(trimmed) {
        return None;
    }
    let resolved = match Url::parse(trimmed) {
        Ok(u) => u,
        Err(_) => base?.join(trimmed).ok()?,
    };
    if !matches!(resolved.scheme(), "http" | "https") {
        return None;
    }
    let frame_origin = resolved.origin().ascii_serialization();
    match base {
        Some(b) => {
            if resolved.origin() != b.origin() {
                Some((frame_origin, resolved.to_string()))
            } else {
                None
            }
        }
        None => Some((frame_origin, resolved.to_string())),
    }
}
