//! Stage 2: Built-in OAuth / SSO Callback Guard (`docs/routing-peek.md` §3, `BWB-1680`).
//!
//! Runs BEFORE user Site Routing Rules whenever `external_links.oauth_guard = true`.
//! Detects:
//! - Loopback callbacks on `localhost`, `*.localhost`, `127.0.0.1`, `[::1]`
//!   (`/callback`, `/oauth*`, `/auth/callback`, `/sso/callback`, `/oidc/callback`,
//!   `/signin-oidc`, or loopback URLs carrying OAuth `code`+`state`/`id_token`/`access_token`)
//! - OAuth/OIDC authorization endpoints (`/authorize`, `/oauth/authorize`,
//!   `/oauth2/authorize`, `/login/oauth/authorize`, or `response_type`+`client_id`+`redirect_uri`)
//! - Device authorization flows (`/login/device`, `/oauth/device`, `/oauth2/device`)
//! - Loopback PKCE / CLI `redirect_uri=http(s)://localhost|127.0.0.1|[::1]...` handshakes
//!
//! Guarantees auth handshakes NEVER route to Little Omasium or a mismatched profile.

use serde::{Deserialize, Serialize};
use url::Url;

/// Specific OAuth / SSO pattern that activated Stage 2 Callback Guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OAuthTriggerKind {
    LoopbackCallback,
    LoopbackRedirectUri,
    DeviceLogin,
    AuthorizeEndpoint,
}

/// Details of an OAuth / SSO handshake detected by Stage 2.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthMatch {
    pub kind: OAuthTriggerKind,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// Returns `true` if `host` refers to the local loopback interface
/// (`localhost`, `*.localhost`, `127.0.0.1`, `[::1]`, or `::1`).
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower == "127.0.0.1"
        || lower == "[::1]"
        || lower == "::1"
}

/// Inspect a Stage-1-cleaned URL to determine whether it is an OAuth / SSO handshake
/// or loopback callback that must be protected by the Callback Guard.
#[must_use]
pub fn detect_oauth_handshake(cleaned_url: &str) -> Option<OAuthMatch> {
    let parsed = Url::parse(cleaned_url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }

    let host = parsed.host_str().map(|h| h.to_ascii_lowercase());
    let path_lower = parsed.path().to_ascii_lowercase();

    // 1. Loopback callback (`localhost` / `127.0.0.1` / `[::1]` + callback/oauth path or OAuth response params).
    if let Some(h) = host.as_deref()
        && is_loopback_host(h)
    {
        if is_loopback_callback_path(&path_lower) {
            return Some(OAuthMatch {
                kind: OAuthTriggerKind::LoopbackCallback,
                reason: format!("loopback OAuth/SSO callback on `{h}{}`", parsed.path()),
                host,
            });
        }
        if has_oauth_callback_query_params(&parsed) {
            return Some(OAuthMatch {
                kind: OAuthTriggerKind::LoopbackCallback,
                reason: format!("loopback OAuth token/code callback on `{h}`"),
                host,
            });
        }
    }

    // 2. Query parameter `redirect_uri` (or `redirect_url` / `callback_url`) targeting loopback.
    for (k, v) in parsed.query_pairs() {
        let key_l = k.to_ascii_lowercase();
        if matches!(
            key_l.as_str(),
            "redirect_uri" | "redirect_url" | "callback_url" | "post_logout_redirect_uri"
        ) && is_loopback_redirect_target(&v)
        {
            return Some(OAuthMatch {
                kind: OAuthTriggerKind::LoopbackRedirectUri,
                reason: format!("OAuth `{k}` points to local loopback callback (`{v}`)"),
                host,
            });
        }
    }

    // 3. Device authorization endpoints (`/login/device`, `/oauth/device`, `/oauth2/device`).
    if is_device_login_path(&path_lower) {
        return Some(OAuthMatch {
            kind: OAuthTriggerKind::DeviceLogin,
            reason: format!("OAuth/SSO device login flow (`{}`)", parsed.path()),
            host,
        });
    }

    // 4. OAuth / OIDC `/authorize` endpoints or explicit `client_id` + `response_type` + `redirect_uri`.
    if is_authorize_path(&path_lower) {
        return Some(OAuthMatch {
            kind: OAuthTriggerKind::AuthorizeEndpoint,
            reason: format!("OAuth/SSO authorization endpoint (`{}`)", parsed.path()),
            host,
        });
    }
    if has_oauth_authorize_query_params(&parsed) {
        return Some(OAuthMatch {
            kind: OAuthTriggerKind::AuthorizeEndpoint,
            reason:
                "OAuth/OIDC authorization query (`client_id` + `response_type` + `redirect_uri`)"
                    .to_owned(),
            host,
        });
    }

    None
}

fn is_loopback_callback_path(path_lower: &str) -> bool {
    let trimmed = path_lower.trim_end_matches('/');
    trimmed == "/callback"
        || trimmed.starts_with("/callback/")
        || trimmed == "/oauth"
        || trimmed.starts_with("/oauth/")
        || trimmed.starts_with("/oauth2")
        || trimmed.starts_with("/oauth_")
        || trimmed.starts_with("/oauth-")
        || trimmed == "/auth/callback"
        || trimmed.starts_with("/auth/callback/")
        || trimmed == "/sso/callback"
        || trimmed.starts_with("/sso/callback/")
        || trimmed == "/oidc/callback"
        || trimmed.starts_with("/oidc/callback/")
        || trimmed == "/signin-oidc"
        || trimmed.ends_with("/callback")
        || trimmed.ends_with("/oauth/callback")
        || trimmed.ends_with("/oauth2/callback")
        || trimmed.ends_with("/auth/callback")
}

fn is_device_login_path(path_lower: &str) -> bool {
    let trimmed = path_lower.trim_end_matches('/');
    trimmed == "/login/device"
        || trimmed.starts_with("/login/device/")
        || trimmed == "/oauth/device"
        || trimmed.starts_with("/oauth/device/")
        || trimmed == "/oauth2/device"
        || trimmed.starts_with("/oauth2/device/")
        || trimmed == "/device/activate"
}

fn is_authorize_path(path_lower: &str) -> bool {
    let trimmed = path_lower.trim_end_matches('/');
    trimmed == "/authorize" || trimmed.ends_with("/authorize")
}

fn has_oauth_callback_query_params(url: &Url) -> bool {
    let mut has_code = false;
    let mut has_state = false;
    let mut has_token = false;
    for (k, v) in url.query_pairs() {
        if v.is_empty() {
            continue;
        }
        match k.to_ascii_lowercase().as_str() {
            "code" => has_code = true,
            "state" => has_state = true,
            "id_token" | "access_token" => has_token = true,
            _ => {}
        }
    }
    (has_code && has_state) || has_token
}

fn has_oauth_authorize_query_params(url: &Url) -> bool {
    let mut has_client_id = false;
    let mut has_response_type = false;
    let mut has_redirect_uri = false;
    for (k, v) in url.query_pairs() {
        if v.is_empty() {
            continue;
        }
        match k.to_ascii_lowercase().as_str() {
            "client_id" => has_client_id = true,
            "response_type" => has_response_type = true,
            "redirect_uri" => has_redirect_uri = true,
            _ => {}
        }
    }
    has_client_id && has_response_type && has_redirect_uri
}

fn is_loopback_redirect_target(raw: &str) -> bool {
    let trimmed = raw.trim();
    if let Ok(parsed) = Url::parse(trimmed)
        && matches!(parsed.scheme(), "http" | "https")
        && let Some(host) = parsed.host_str()
    {
        return is_loopback_host(host);
    }
    false
}
