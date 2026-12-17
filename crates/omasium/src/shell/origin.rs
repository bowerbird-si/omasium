//! Inspectable origin classification, security presentation, canonical URL
//! cleaning, and tab title formatting (`BWB-1498`, `docs/plan.md`,
//! `docs/right-panel.md`).

/// Trust/transport classification for the committed origin display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginSecurity {
    /// Empty or uncommitted provisional tab.
    Blank,
    /// Built-in or compiled local `omasium://` surface (no network lock icon).
    Internal,
    /// Authenticated encrypted `https://` origin.
    Secure,
    /// Loopback local development `http://` origin (`localhost`, `127.0.0.1`, `[::1]`).
    LocalHttp,
    /// Unencrypted remote `http://` origin — must render with conspicuous warning styling.
    Insecure,
}

/// Structured display segments for the 30 px top chrome bar's Origin Pill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OriginDisplay {
    pub security: OriginSecurity,
    /// Visible scheme prefix when meaningful (`"http://"` for HTTP, `"omasium://"` for internal).
    pub scheme_prefix: String,
    /// Primary host (and non-standard port, e.g. `example.com:8080`, or internal route name).
    pub host: String,
    /// Muted path/query suffix (e.g. `"/omarchy/shell/pull/482"`).
    pub path: String,
    /// Full committed URL for inspection and editing (`Ctrl+L`).
    pub full_url: String,
}

impl OriginDisplay {
    /// True when this origin requires conspicuous insecure-connection warning styling.
    #[must_use]
    pub const fn is_insecure_warning(&self) -> bool {
        matches!(self.security, OriginSecurity::Insecure)
    }

    /// Quiet compact identity glyph (retained for unit tests; chrome uses embedded SVGs).
    #[cfg(test)]
    #[must_use]
    pub const fn badge_glyph(&self) -> &'static str {
        match self.security {
            OriginSecurity::Secure => "🔒",
            OriginSecurity::Insecure => "⚠",
            OriginSecurity::LocalHttp => "⌂",
            OriginSecurity::Internal => "◎",
            OriginSecurity::Blank => "○",
        }
    }

    /// Concise human-readable transport/security label for tooltips and `About`.
    #[must_use]
    pub const fn security_label(&self) -> &'static str {
        match self.security {
            OriginSecurity::Secure => "HTTPS",
            OriginSecurity::Insecure => "Not secure",
            OriginSecurity::LocalHttp => "Local HTTP",
            OriginSecurity::Internal => "Omasium",
            OriginSecurity::Blank => "New tab",
        }
    }
}

/// Classify a committed URL into inspectable origin display segments.
///
/// Rules:
/// - `https://`: quiet `Secure` styling; hides redundant `:443`, keeps unusual ports visible.
/// - `http://` on loopback (`localhost`, `*.localhost`, `127.0.0.1`, `[::1]`): quiet `LocalHttp`.
/// - `http://` on any non-localhost host: conspicuous `Insecure` warning styling with `http://` shown.
/// - `omasium://`: clean internal `Internal` styling without a network lock icon.
#[must_use]
pub fn classify_origin(raw_url: &str) -> OriginDisplay {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return OriginDisplay {
            security: OriginSecurity::Blank,
            scheme_prefix: String::new(),
            host: "Search or enter URL".into(),
            path: String::new(),
            full_url: String::new(),
        };
    }

    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "omasium://") {
        let rest_clean = rest.trim_end_matches('/');
        let (host, path) = split_authority_and_tail(rest_clean);
        return OriginDisplay {
            security: OriginSecurity::Internal,
            scheme_prefix: "omasium://".into(),
            host: host.to_owned(),
            path: path.to_owned(),
            full_url: trimmed.to_owned(),
        };
    }

    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "https://") {
        let (authority, tail) = split_authority_and_tail(rest);
        let host = normalize_display_authority(authority, Some(443));
        let path = trim_root_slash(tail).to_owned();
        return OriginDisplay {
            security: OriginSecurity::Secure,
            scheme_prefix: String::new(),
            host,
            path,
            full_url: trimmed.to_owned(),
        };
    }

    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "http://") {
        let (authority, tail) = split_authority_and_tail(rest);
        let host_only = extract_host_only(authority);
        let security = if is_loopback_host(host_only) {
            OriginSecurity::LocalHttp
        } else {
            OriginSecurity::Insecure
        };
        let host = normalize_display_authority(authority, Some(80));
        let path = trim_root_slash(tail).to_owned();
        return OriginDisplay {
            security,
            scheme_prefix: "http://".into(),
            host,
            path,
            full_url: trimmed.to_owned(),
        };
    }

    OriginDisplay {
        security: OriginSecurity::Internal,
        scheme_prefix: String::new(),
        host: trimmed.to_owned(),
        path: String::new(),
        full_url: trimmed.to_owned(),
    }
}

/// Return true if `host` is a local loopback origin exempt from remote HTTP warnings.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let lower = host.trim().to_ascii_lowercase();
    let unbracketed = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&lower);
    unbracketed == "localhost"
        || unbracketed.ends_with(".localhost")
        || unbracketed == "127.0.0.1"
        || unbracketed == "::1"
        || is_ipv4_loopback(unbracketed)
}

fn is_ipv4_loopback(host: &str) -> bool {
    let mut parts = host.split('.');
    let Some(first) = parts.next().and_then(|p| p.parse::<u8>().ok()) else {
        return false;
    };
    if first != 127 {
        return false;
    }
    let mut count = 1usize;
    for part in parts {
        if part.parse::<u8>().is_err() {
            return false;
        }
        count += 1;
    }
    count == 4
}

/// Extract host (without port) from a URL for history/archive indexing.
#[must_use]
pub fn host_from_url(raw_url: &str) -> String {
    let origin = classify_origin(raw_url);
    match origin.security {
        OriginSecurity::Internal => format!("omasium://{}", origin.host),
        OriginSecurity::Blank => String::new(),
        _ => extract_host_only(&origin.host).to_ascii_lowercase(),
    }
}

/// Produce a cleaned canonical URL for notes, bookmarks, and history storage:
/// - Strips `#fragment`
/// - Lowercases scheme and host
/// - Removes common tracking query parameters (`utm_*`, `fbclid`, `gclid`, `mc_cid`, `mc_eid`)
#[must_use]
pub fn canonical_url(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let Some(scheme_end) = without_frag.find("://") else {
        return without_frag.to_owned();
    };
    let scheme = without_frag[..scheme_end].to_ascii_lowercase();
    let rest = &without_frag[scheme_end + 3..];
    let (authority, tail) = split_authority_and_tail(rest);
    let authority_lower = authority.to_ascii_lowercase();

    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (tail, None),
    };
    let mut out = format!("{scheme}://{authority_lower}{path}");
    if let Some(q) = query {
        let kept: Vec<&str> = q
            .split('&')
            .filter(|pair| !pair.is_empty())
            .filter(|pair| {
                let key = pair.split('=').next().unwrap_or("").to_ascii_lowercase();
                !(key.starts_with("utm_")
                    || matches!(
                        key.as_str(),
                        "fbclid" | "gclid" | "dclid" | "mc_cid" | "mc_eid" | "igshid"
                    ))
            })
            .collect();
        if !kept.is_empty() {
            out.push('?');
            out.push_str(&kept.join("&"));
        }
    }
    out
}

/// Clean human-readable label for a tab row in the vertical left rail.
#[must_use]
pub fn tab_display_label(title: &str, url: &str) -> String {
    let t = title.trim();
    if !t.is_empty() && t != url.trim() {
        return t.to_owned();
    }
    let origin = classify_origin(url);
    match origin.security {
        OriginSecurity::Blank => "New tab".into(),
        OriginSecurity::Internal => match origin.host.as_str() {
            "start" => "Start".into(),
            "about" => "About Omasium".into(),
            "surface-test" => "GPU Surface Test".into(),
            "journal" => "Journal".into(),
            "draft" => "Draft".into(),
            "geometry" => "Geometry".into(),
            "controls" => "Controls".into(),
            other if !other.is_empty() => other.to_owned(),
            _ => "Omasium".into(),
        },
        _ if !origin.host.is_empty() => origin.host,
        _ => "Untitled".into(),
    }
}

fn strip_prefix_ascii_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() {
        return None;
    }
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &input[prefix.len()..])
}

fn split_authority_and_tail(rest: &str) -> (&str, &str) {
    match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    }
}

fn trim_root_slash(tail: &str) -> &str {
    if tail == "/" { "" } else { tail }
}

fn extract_host_only(authority: &str) -> &str {
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if host_port.starts_with('[') {
        if let Some(end) = host_port.find(']') {
            return &host_port[..=end];
        }
        return host_port;
    }
    host_port
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(host_port)
}

fn normalize_display_authority(authority: &str, default_port: Option<u16>) -> String {
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);
    if let Some(after_open) = host_port.strip_prefix('[')
        && let Some((ipv6, tail)) = after_open.split_once(']')
    {
        let host = format!("[{}]", ipv6.to_ascii_lowercase());
        if let Some(port_str) = tail.strip_prefix(':')
            && let Ok(port) = port_str.parse::<u16>()
            && default_port != Some(port)
        {
            return format!("{host}:{port}");
        }
        return host;
    }
    if let Some((host, port_str)) = host_port.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        let host_lower = host.to_ascii_lowercase();
        return if default_port == Some(port) {
            host_lower
        } else {
            format!("{host_lower}:{port}")
        };
    }
    host_port.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_https_internal_loopback_and_insecure_http_distinctly() {
        let https = classify_origin("https://github.com/omarchy/shell/pull/482");
        assert_eq!(https.security, OriginSecurity::Secure);
        assert!(!https.is_insecure_warning());
        assert_eq!(https.scheme_prefix, "");
        assert_eq!(https.host, "github.com");
        assert_eq!(https.path, "/omarchy/shell/pull/482");
        assert_eq!(https.badge_glyph(), "🔒");

        // Unusual HTTPS port remains inspectable.
        let https_port = classify_origin("https://Staging.Example.com:8443/app");
        assert_eq!(https_port.security, OriginSecurity::Secure);
        assert_eq!(https_port.host, "staging.example.com:8443");
        assert_eq!(https_port.path, "/app");

        // Default :443 port elides cleanly.
        let https_default = classify_origin("https://example.com:443/");
        assert_eq!(https_default.host, "example.com");
        assert_eq!(https_default.path, "");

        // Non-localhost HTTP triggers conspicuous insecure warning!
        let insecure = classify_origin("http://example.com/login");
        assert_eq!(insecure.security, OriginSecurity::Insecure);
        assert!(insecure.is_insecure_warning());
        assert_eq!(insecure.scheme_prefix, "http://");
        assert_eq!(insecure.host, "example.com");
        assert_eq!(insecure.path, "/login");
        assert_eq!(insecure.badge_glyph(), "⚠");
        assert_eq!(insecure.security_label(), "Not secure");

        // Loopback HTTP origins are NOT flagged as remote insecure warnings.
        for local_url in [
            "http://localhost:3000/api",
            "http://127.0.0.1:8080/tab/0",
            "http://127.0.0.15:9000/",
            "http://[::1]:5173/dev",
            "http://app.localhost:4000/",
        ] {
            let local = classify_origin(local_url);
            assert_eq!(
                local.security,
                OriginSecurity::LocalHttp,
                "expected LocalHttp for {local_url}"
            );
            assert!(!local.is_insecure_warning());
            assert_eq!(local.scheme_prefix, "http://");
        }

        // Internal omasium:// pages identify themselves locally with no network lock icon.
        let internal = classify_origin("omasium://journal/");
        assert_eq!(internal.security, OriginSecurity::Internal);
        assert!(!internal.is_insecure_warning());
        assert_eq!(internal.scheme_prefix, "omasium://");
        assert_eq!(internal.host, "journal");
        assert_ne!(internal.badge_glyph(), "🔒");
    }

    #[test]
    fn canonical_url_strips_tracking_params_and_fragments() {
        assert_eq!(
            canonical_url(
                "https://GitHub.com/omarchy/shell?utm_source=x&tab=files&fbclid=123#diff-1"
            ),
            "https://github.com/omarchy/shell?tab=files"
        );
        assert_eq!(
            canonical_url("https://example.com/post?utm_campaign=launch#top"),
            "https://example.com/post"
        );
    }

    #[test]
    fn tab_display_label_falls_back_cleanly() {
        assert_eq!(
            tab_display_label("Following the Scheldt", "omasium://journal/"),
            "Following the Scheldt"
        );
        assert_eq!(tab_display_label("", "omasium://journal/"), "Journal");
        assert_eq!(
            tab_display_label("https://example.com/docs", "https://example.com/docs"),
            "example.com"
        );
    }
}
