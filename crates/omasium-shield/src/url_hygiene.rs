//! Layer 1: URL Hygiene, Bounce-Tracker Debouncing, and HTTPS-First Upgrade (`BWB-1660`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::{Url, form_urlencoded};

use crate::types::normalize_host;

/// Controls which Layer 1 URL transformations are enabled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UrlHygieneConfig {
    pub strip_params: bool,
    pub debounce: bool,
    pub https_upgrade: bool,
}

impl Default for UrlHygieneConfig {
    fn default() -> Self {
        Self {
            strip_params: true,
            debounce: true,
            https_upgrade: true,
        }
    }
}

/// Outcome of running a URL through Layer 1 hygiene.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlHygieneResult {
    pub url: String,
    pub changed: bool,
    pub stripped_params: Vec<String>,
    pub debounced_from: Option<String>,
    pub upgraded_to_https: bool,
}

/// Curated tracking query parameters stripped universally (case-insensitive).
///
/// Any parameter starting with `utm_` is also stripped automatically.
const UNIVERSAL_TRACKING_PARAMS: &[&str] = &[
    "fbclid",
    "gclid",
    "gbraid",
    "wbraid",
    "dclid",
    "gclsrc",
    "msclkid",
    "mc_cid",
    "mc_eid",
    "igshid",
    "igsh",
    "yclid",
    "twclid",
    "ttclid",
    "li_fat_id",
    "s_kwcid",
    "_hsenc",
    "_hsmi",
    "hsctatracking",
    "mkt_tok",
    "vero_id",
    "vero_conv",
    "oly_enc_id",
    "oly_anon_id",
    "rb_clickid",
    "wickedid",
    "epik",
    "fb_action_ids",
    "fb_action_types",
    "fb_source",
    "fb_ref",
];

/// Maximum bounce-tracker unwrap hops to prevent cyclic redirect loops.
const MAX_DEBOUNCE_HOPS: usize = 4;

/// Run full Layer 1 hygiene: bounce-tracker debounce -> tracking param strip -> HTTPS-First upgrade.
pub fn clean_url(raw_url: &str, config: UrlHygieneConfig) -> UrlHygieneResult {
    let mut current = raw_url.to_owned();
    let mut debounced_from = None;
    let mut stripped_params = Vec::new();
    let mut upgraded_to_https = false;

    if config.debounce
        && let Some((unwrapped, original_host)) = debounce_redirect_url(&current)
    {
        debounced_from = Some(original_host);
        current = unwrapped;
    }

    if config.strip_params {
        let (cleaned, removed) = strip_tracking_params(&current);
        if !removed.is_empty() {
            current = cleaned;
            stripped_params = removed;
        }
    }

    if config.https_upgrade
        && let Some(upgraded) = upgrade_https(&current)
    {
        current = upgraded;
        upgraded_to_https = true;
    }

    let changed = current != raw_url;
    UrlHygieneResult {
        url: current,
        changed,
        stripped_params,
        debounced_from,
        upgraded_to_https,
    }
}

/// Strip tracking query parameters (`utm_*`, `fbclid`, `gclid`, `msclkid`, `mc_cid`, `mc_eid`,
/// `igshid`, etc.) while preserving non-tracking query params, paths, and fragments.
///
/// Returns `(cleaned_url, removed_param_names)`. If no tracking parameters are found, returns
/// the original string verbatim without re-encoding unrelated parameters.
pub fn strip_tracking_params(raw_url: &str) -> (String, Vec<String>) {
    let Ok(mut parsed) = Url::parse(raw_url) else {
        return (raw_url.to_owned(), Vec::new());
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return (raw_url.to_owned(), Vec::new());
    }
    if parsed.query().is_none() {
        return (raw_url.to_owned(), Vec::new());
    }

    let host = parsed.host_str().map(normalize_host).unwrap_or_default();
    let mut kept: Vec<(String, String)> = Vec::new();
    let mut removed: Vec<String> = Vec::new();

    for (key, value) in parsed.query_pairs() {
        if is_tracking_param(&host, &key) {
            removed.push(key.into_owned());
        } else {
            kept.push((key.into_owned(), value.into_owned()));
        }
    }

    if removed.is_empty() {
        return (raw_url.to_owned(), Vec::new());
    }

    if kept.is_empty() {
        parsed.set_query(None);
    } else {
        let mut serializer = form_urlencoded::Serializer::new(String::new());
        for (k, v) in kept {
            serializer.append_pair(&k, &v);
        }
        let encoded = serializer.finish();
        parsed.set_query(Some(&encoded));
    }

    (parsed.into(), removed)
}

/// Returns `true` if `param_name` is a known tracking parameter (optionally scoped to `host`).
pub fn is_tracking_param(host: &str, param_name: &str) -> bool {
    let lower = param_name.to_ascii_lowercase();
    if lower.starts_with("utm_") {
        return true;
    }
    if UNIVERSAL_TRACKING_PARAMS.contains(&lower.as_str()) {
        return true;
    }
    // Host-scoped sharing tracker parameters (`si` on YouTube/Spotify) so we never
    // accidentally strip legitimate `si` parameters on unrelated web apps.
    if lower == "si"
        && (host == "youtu.be"
            || host == "youtube.com"
            || host.ends_with(".youtube.com")
            || host == "open.spotify.com")
    {
        return true;
    }
    false
}

/// Unwrap known redirect bounce trackers (`l.facebook.com`, `out.reddit.com`,
/// `safelinks.protection.outlook.com`, `t.co` when target param present, etc.) to their
/// direct `http(s)://` destination.
///
/// Returns `Some((direct_destination_url, first_bounce_host))` if unwrapped, or `None`.
pub fn debounce_redirect_url(raw_url: &str) -> Option<(String, String)> {
    let mut current = Url::parse(raw_url).ok()?;
    let mut first_bounce_host: Option<String> = None;

    for _ in 0..MAX_DEBOUNCE_HOPS {
        if !matches!(current.scheme(), "http" | "https") {
            break;
        }
        let host = current.host_str().map(normalize_host)?;
        let path = current.path().to_ascii_lowercase();
        let Some(param_names) = bounce_target_params(&host, &path) else {
            break;
        };

        let mut candidate_target: Option<String> = None;
        for (k, v) in current.query_pairs() {
            if param_names.iter().any(|p| k.eq_ignore_ascii_case(p)) && !v.trim().is_empty() {
                candidate_target = Some(v.into_owned());
                break;
            }
        }

        let Some(target_str) = candidate_target else {
            break;
        };

        // Security check: only unwrap to a valid http(s) URL with a real host.
        let Ok(next_url) = Url::parse(target_str.trim()) else {
            break;
        };
        if !matches!(next_url.scheme(), "http" | "https") || next_url.host_str().is_none() {
            break;
        }
        if next_url == current {
            break;
        }

        if first_bounce_host.is_none() {
            first_bounce_host = Some(host);
        }
        current = next_url;
    }

    first_bounce_host.map(|bounce_host| (current.into(), bounce_host))
}

fn bounce_target_params(host: &str, lower_path: &str) -> Option<&'static [&'static str]> {
    if matches!(
        host,
        "l.facebook.com" | "lm.facebook.com" | "l.instagram.com" | "l.messenger.com"
    ) {
        return Some(&["u"]);
    }
    if (host == "m.facebook.com" || host == "www.facebook.com" || host == "facebook.com")
        && lower_path == "/l.php"
    {
        return Some(&["u"]);
    }
    if host == "out.reddit.com" {
        return Some(&["url"]);
    }
    if host == "safelinks.protection.outlook.com"
        || host.ends_with(".safelinks.protection.outlook.com")
    {
        return Some(&["url"]);
    }
    if host == "t.co" {
        // Only unwrap when a target query parameter is explicitly present.
        return Some(&["url", "u", "target"]);
    }
    if (host == "www.google.com" || host == "google.com") && lower_path == "/url" {
        return Some(&["q", "url"]);
    }
    if host == "slack-redir.net" || host == "exit.sc" {
        return Some(&["url"]);
    }
    if host == "steamcommunity.com" && (lower_path == "/linkfilter" || lower_path == "/linkfilter/")
    {
        return Some(&["u", "url"]);
    }
    if host == "vk.com" && lower_path == "/away.php" {
        return Some(&["to"]);
    }
    None
}

/// Upgrade an `http://` URL to `https://` unless the host is strictly exempt
/// (`localhost`, `127.0.0.1`, `::1`, private LAN RFC1918 IPs, `*.local`, `*.ts.net`, etc.).
///
/// Returns `Some(upgraded_url)` when upgraded, or `None` when left unchanged.
pub fn upgrade_https(raw_url: &str) -> Option<String> {
    let mut parsed = Url::parse(raw_url).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed.host_str()?;
    if is_https_upgrade_exempt(host) {
        return None;
    }
    let was_default_http_port = parsed.port() == Some(80);
    if was_default_http_port {
        let _ = parsed.set_port(None);
    }
    parsed.set_scheme("https").ok()?;
    Some(parsed.into())
}

/// Returns `true` when `host` MUST NOT be upgraded from `http://` to `https://`
/// (`docs/shield.md` §2 Layer 1).
///
/// Exempts:
/// - `localhost` and `*.localhost`
/// - Loopback (`127.0.0.0/8`, `::1`)
/// - Private LAN RFC1918 IPv4 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`)
/// - Link-local & Tailscale CGNAT (`169.254.0.0/16`, `100.64.0.0/10`, `0.0.0.0`)
/// - IPv6 unique-local (`fc00::/7`), link-local (`fe80::/10`), unspecified (`::`),
///   and IPv4-mapped private/loopback addresses
/// - `*.local` (mDNS), `*.ts.net` (Tailscale MagicDNS), `*.home.arpa`
pub fn is_https_upgrade_exempt(raw_host: &str) -> bool {
    let host = normalize_host(raw_host);
    if host.is_empty() {
        return true;
    }

    if host == "localhost"
        || host.ends_with(".localhost")
        || host == "local"
        || host.ends_with(".local")
        || host == "ts.net"
        || host.ends_with(".ts.net")
        || host == "home.arpa"
        || host.ends_with(".home.arpa")
    {
        return true;
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_private_or_local_ip(ip);
    }

    false
}

fn is_private_or_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_local_ipv4(v4),
        IpAddr::V6(v6) => is_private_or_local_ipv6(v6),
    }
}

fn is_private_or_local_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    let is_cgnat_tailscale = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64; // 100.64.0.0/10
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || is_cgnat_tailscale
}

fn is_private_or_local_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = v6.to_ipv4_mapped() {
        return is_private_or_local_ipv4(mapped_v4);
    }
    let seg0 = v6.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
    let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
    v6.is_loopback() || v6.is_unspecified() || is_unique_local || is_link_local
}
