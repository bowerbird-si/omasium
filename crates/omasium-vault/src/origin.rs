//! Strict committed-origin and exact eTLD+1 matching (`BWB-1676`, `docs/auth-extensions.md` §3).
//!
//! Never trusts page-supplied strings, never downgrades HTTPS credentials to HTTP,
//! respects multi-label public suffixes (so `evil.github.io` never matches `victim.github.io`),
//! and blocks silent autofill across mismatched `<iframe>` origins.

use crate::error::VaultError;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::IpAddr;
use url::{Host, Url};

/// Common multi-label public suffixes where eTLD+1 requires three labels
/// (so `a.github.io` and `b.github.io` or `a.co.uk` and `b.co.uk` are distinct sites).
const MULTI_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
    // Country-code SLDs
    "ac.jp",
    "ac.uk",
    "co.id",
    "co.il",
    "co.in",
    "co.jp",
    "co.kr",
    "co.nz",
    "co.th",
    "co.uk",
    "co.za",
    "com.ar",
    "com.au",
    "com.br",
    "com.cn",
    "com.hk",
    "com.mx",
    "com.my",
    "com.ph",
    "com.sg",
    "com.tr",
    "com.tw",
    "com.ua",
    "edu.au",
    "edu.cn",
    "gov.au",
    "gov.br",
    "gov.uk",
    "ne.jp",
    "net.au",
    "net.br",
    "net.nz",
    "or.jp",
    "org.au",
    "org.nz",
    "org.uk",
    // Private/shared hosting suffixes from PSL
    "appspot.com",
    "azurewebsites.net",
    "cloudfront.net",
    "firebaseapp.com",
    "fly.dev",
    "github.io",
    "gitlab.io",
    "herokuapp.com",
    "netlify.app",
    "pages.dev",
    "onrender.com",
    "railway.app",
    "s3.amazonaws.com",
    "vercel.app",
    "web.app",
    "workers.dev",
];

/// Trusted committed browser origin (`scheme`, normalized `host`, effective `port`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CommittedOrigin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl CommittedOrigin {
    /// Parse a committed `http` or `https` URL into a strict [`CommittedOrigin`].
    pub fn parse(raw: &str) -> Result<Self, VaultError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(VaultError::InvalidOrigin {
                raw: raw.to_owned(),
                reason: "origin URL cannot be empty".to_owned(),
            });
        }
        let parsed = Url::parse(trimmed).map_err(|err| VaultError::InvalidOrigin {
            raw: trimmed.to_owned(),
            reason: err.to_string(),
        })?;
        Self::from_url(&parsed)
    }

    /// Construct from a parsed [`Url`], rejecting non-`http(s)` or hostless URLs.
    pub fn from_url(url: &Url) -> Result<Self, VaultError> {
        let scheme = url.scheme().to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https") {
            return Err(VaultError::InvalidOrigin {
                raw: url.as_str().to_owned(),
                reason: format!("unsupported scheme '{scheme}'; only http/https are eligible"),
            });
        }
        let host = match url.host() {
            Some(Host::Domain(d)) => {
                let norm = d.trim_end_matches('.').to_ascii_lowercase();
                if norm.is_empty() {
                    return Err(VaultError::InvalidOrigin {
                        raw: url.as_str().to_owned(),
                        reason: "empty host".to_owned(),
                    });
                }
                norm
            }
            Some(Host::Ipv4(ip)) => ip.to_string(),
            Some(Host::Ipv6(ip)) => format!("[{ip}]"),
            None => {
                return Err(VaultError::InvalidOrigin {
                    raw: url.as_str().to_owned(),
                    reason: "origin has no host".to_owned(),
                });
            }
        };
        let port = url
            .port_or_known_default()
            .ok_or_else(|| VaultError::InvalidOrigin {
                raw: url.as_str().to_owned(),
                reason: "could not determine port".to_owned(),
            })?;
        Ok(Self { scheme, host, port })
    }

    /// Canonical origin serialization (`https://example.com` or `https://example.com:8443`).
    #[must_use]
    pub fn as_origin_string(&self) -> String {
        let is_default_port = (self.scheme == "https" && self.port == 443)
            || (self.scheme == "http" && self.port == 80);
        if is_default_port {
            format!("{}://{}", self.scheme, self.host)
        } else {
            format!("{}://{}:{}", self.scheme, self.host, self.port)
        }
    }

    /// Returns `true` when the committed origin uses `https`.
    #[must_use]
    pub fn is_https(&self) -> bool {
        self.scheme == "https"
    }

    /// Returns `true` for loopback hosts (`localhost`, `127.0.0.1`, `[::1]`).
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        self.host == "localhost" || self.host == "127.0.0.1" || self.host == "[::1]"
    }

    /// Compute the exact registrable domain (eTLD+1) for this origin's host.
    #[must_use]
    pub fn registrable_domain(&self) -> String {
        registrable_domain_for_host(&self.host)
    }
}

impl fmt::Display for CommittedOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_origin_string())
    }
}

/// Compute the registrable domain (eTLD+1) of a normalized hostname.
///
/// IP literals and single-label hosts (such as `localhost`) return themselves verbatim.
#[must_use]
pub fn registrable_domain_for_host(raw_host: &str) -> String {
    let host = raw_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return host;
    }
    let ip_candidate = host.trim_start_matches('[').trim_end_matches(']');
    if ip_candidate.parse::<IpAddr>().is_ok() {
        return host;
    }

    let labels: Vec<&str> = host.split('.').filter(|s| !s.is_empty()).collect();
    if labels.len() <= 2 {
        return labels.join(".");
    }

    // Check longest multi-label public suffix match first (3-label then 2-label).
    for suffix_len in [3usize, 2] {
        if labels.len() > suffix_len {
            let tail = labels[labels.len() - suffix_len..].join(".");
            if MULTI_LABEL_PUBLIC_SUFFIXES.contains(&tail.as_str()) {
                return labels[labels.len() - (suffix_len + 1)..].join(".");
            }
        }
    }

    // Standard single-label TLD: eTLD+1 is the final 2 labels.
    labels[labels.len() - 2..].join(".")
}

/// Matching strictness used by [`OriginMatcher`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginMatchPolicy {
    /// Require identical scheme, normalized host, and effective port.
    ExactOrigin,
    /// Match exact origin first, then exact eTLD+1 registrable domain (never downgrading HTTPS->HTTP).
    #[default]
    ExactRegistrableDomain,
}

/// Rank indicating how closely a vault credential matched the committed target origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchStrength {
    /// Exact scheme + host + port match.
    ExactOrigin,
    /// Exact registrable domain (eTLD+1) match without protocol downgrade.
    ExactRegistrableDomain,
}

/// Result of verifying the focused form's frame origin against the top-level committed origin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FrameOriginCheck {
    /// Focused form lives directly in the top-level committed document.
    TopLevel { origin: CommittedOrigin },
    /// Focused form lives in a same-origin `<iframe>`.
    SameOrigin { origin: CommittedOrigin },
    /// Focused form lives in a cross-origin `<iframe>`: silent autofill MUST be refused.
    CrossOriginMismatch {
        top_level_origin: CommittedOrigin,
        iframe_origin: CommittedOrigin,
        same_registrable_domain: bool,
        reason: String,
    },
}

/// Strict origin and eTLD+1 credential matcher + cross-origin iframe guard.
#[derive(Clone, Copy, Debug, Default)]
pub struct OriginMatcher {
    policy: OriginMatchPolicy,
}

impl OriginMatcher {
    #[must_use]
    pub const fn new(policy: OriginMatchPolicy) -> Self {
        Self { policy }
    }

    #[must_use]
    pub const fn policy(&self) -> OriginMatchPolicy {
        self.policy
    }

    /// Evaluate whether the focused login form belongs to the top-level origin,
    /// a same-origin iframe, or a mismatched cross-origin iframe.
    ///
    /// ANY mismatch in scheme, host, or port between `top_level` and `iframe`
    /// produces [`FrameOriginCheck::CrossOriginMismatch`].
    #[must_use]
    pub fn evaluate_frame(
        &self,
        top_level: &CommittedOrigin,
        iframe: Option<&CommittedOrigin>,
    ) -> FrameOriginCheck {
        let Some(frame) = iframe else {
            return FrameOriginCheck::TopLevel {
                origin: top_level.clone(),
            };
        };

        if frame == top_level {
            return FrameOriginCheck::SameOrigin {
                origin: frame.clone(),
            };
        }

        let same_etld = frame.registrable_domain() == top_level.registrable_domain();
        let reason = format!(
            "refusing silent autofill into cross-origin iframe '{}' embedded inside '{}'",
            frame.as_origin_string(),
            top_level.as_origin_string()
        );
        FrameOriginCheck::CrossOriginMismatch {
            top_level_origin: top_level.clone(),
            iframe_origin: frame.clone(),
            same_registrable_domain: same_etld,
            reason,
        }
    }

    /// Match a vault credential's stored URL or host entry against `target`.
    ///
    /// Security invariants:
    /// - Rejects non-http(s) URLs (`javascript:`, `data:`, etc.).
    /// - Never autofills an `https://` credential into an `http://` page.
    /// - Bare hostnames (e.g. `github.com`) only match `https://` (or loopback `http://`).
    /// - Never uses substring matching (`evil-github.com` or `github.com.evil.net` never match).
    /// - Respects multi-label public suffixes (`evil.github.io` never matches `victim.github.io`).
    #[must_use]
    pub fn match_candidate_url(
        &self,
        target: &CommittedOrigin,
        candidate_raw: &str,
    ) -> Option<MatchStrength> {
        let trimmed = candidate_raw.trim();
        if trimmed.is_empty() {
            return None;
        }

        if trimmed.contains("://") {
            let candidate = CommittedOrigin::parse(trimmed).ok()?;
            return self.match_origins(target, &candidate);
        }

        // Reject dangerous scheme-like prefixes without `://` (e.g. `javascript:foo`).
        if trimmed.contains(':') && !trimmed.starts_with('[') {
            // Allow `host:port` ONLY if suffix is a valid port number and prefix has no spaces.
            let (host_part, port_part) = trimmed.rsplit_once(':')?;
            let port: u16 = port_part.parse().ok()?;
            if host_part.contains(':') || host_part.contains('/') || host_part.is_empty() {
                return None;
            }
            let synth_scheme = if target.is_loopback() && !target.is_https() {
                "http"
            } else {
                "https"
            };
            let candidate =
                CommittedOrigin::parse(&format!("{synth_scheme}://{host_part}:{port}")).ok()?;
            return self.match_origins(target, &candidate);
        }

        // Bare hostname (optionally with path like `github.com/login`).
        let host_only = trimmed.split('/').next()?.trim_end_matches('.');
        if host_only.is_empty() || host_only.contains(char::is_whitespace) {
            return None;
        }

        // Bare hostnames default to HTTPS (except loopback dev origins).
        if !target.is_https() && !target.is_loopback() {
            return None;
        }
        let synth_scheme = if target.is_https() { "https" } else { "http" };
        let candidate = CommittedOrigin::parse(&format!("{synth_scheme}://{host_only}")).ok()?;
        let norm_host = candidate.host.clone();

        if target.host == norm_host {
            return Some(MatchStrength::ExactOrigin);
        }
        if self.policy == OriginMatchPolicy::ExactRegistrableDomain
            && !is_ip_or_single_label(&norm_host)
            && !is_ip_or_single_label(&target.host)
            && target.registrable_domain() == candidate.registrable_domain()
        {
            return Some(MatchStrength::ExactRegistrableDomain);
        }
        None
    }

    fn match_origins(
        &self,
        target: &CommittedOrigin,
        candidate: &CommittedOrigin,
    ) -> Option<MatchStrength> {
        // Hard security rule: never downgrade an HTTPS credential onto an HTTP page.
        if candidate.is_https() && !target.is_https() {
            return None;
        }
        // Require matching scheme (HTTP credentials also should not silently cross schemes under ExactOrigin).
        if candidate.scheme != target.scheme {
            // Allow upgrading an old http:// stored URL to https:// ONLY under ExactRegistrableDomain
            // if the host matches and ports are default.
            if self.policy == OriginMatchPolicy::ExactOrigin {
                return None;
            }
            let both_default_ports = (candidate.scheme == "http" && candidate.port == 80)
                && (target.scheme == "https" && target.port == 443);
            if !both_default_ports {
                return None;
            }
        } else if candidate.port != target.port {
            return None;
        }

        if target.host == candidate.host {
            return Some(MatchStrength::ExactOrigin);
        }

        if self.policy == OriginMatchPolicy::ExactRegistrableDomain
            && !is_ip_or_single_label(&candidate.host)
            && !is_ip_or_single_label(&target.host)
            && target.registrable_domain() == candidate.registrable_domain()
        {
            return Some(MatchStrength::ExactRegistrableDomain);
        }

        None
    }
}

fn is_ip_or_single_label(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<IpAddr>().is_ok() || !host.contains('.')
}
