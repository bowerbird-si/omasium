//! Network route interception (`page:route`), glob/regex URL matching,
//! live JSONL event streams (`console`, `pageerror`, `request`, `response`,
//! `download`, `popup`, `navigation`, `dialog`), and default sensitive-header
//! redaction (`docs/cli.md`).

use crate::error::AutomationError;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use url::Url;

/// Placeholder replacing sensitive headers, cookies, and URL secrets in traces/streams.
pub const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Compiled URL pattern supporting Playwright-style globs (`**/api/**`, `**/*.{png,jpg}`)
/// and regular expressions (`regex:^https://example\.com/v\d+/`).
#[derive(Clone, Debug)]
pub struct UrlPattern {
    raw: String,
    is_regex: bool,
    compiled: Regex,
}

impl UrlPattern {
    /// Parse a pattern string. Strings prefixed with `regex:` compile directly as
    /// regexes; all other strings compile as Playwright-style URL globs.
    pub fn parse(raw: &str) -> Result<Self, AutomationError> {
        if let Some(re_src) = raw.strip_prefix("regex:") {
            Self::regex(re_src)
        } else {
            Self::glob(raw)
        }
    }

    /// Compile a Playwright-style glob (`**`, `*`, `?`, `{a,b}`).
    pub fn glob(pattern: &str) -> Result<Self, AutomationError> {
        let regex_src = glob_to_regex(pattern)?;
        let compiled =
            Regex::new(&regex_src).map_err(|err| AutomationError::InvalidRoutePattern {
                pattern: pattern.to_owned(),
                reason: err.to_string(),
            })?;
        Ok(Self {
            raw: pattern.to_owned(),
            is_regex: false,
            compiled,
        })
    }

    /// Compile a raw regular expression pattern.
    pub fn regex(pattern: &str) -> Result<Self, AutomationError> {
        let compiled = Regex::new(pattern).map_err(|err| AutomationError::InvalidRoutePattern {
            pattern: pattern.to_owned(),
            reason: err.to_string(),
        })?;
        Ok(Self {
            raw: pattern.to_owned(),
            is_regex: true,
            compiled,
        })
    }

    /// Return true if `url` matches this pattern.
    #[must_use]
    pub fn matches(&self, url: &str) -> bool {
        self.compiled.is_match(url)
    }

    /// Return the original pattern string.
    #[must_use]
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Return true if constructed as a regular expression.
    #[must_use]
    pub const fn is_regex(&self) -> bool {
        self.is_regex
    }
}

impl PartialEq for UrlPattern {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw && self.is_regex == other.is_regex
    }
}

impl Eq for UrlPattern {}

/// Convert a Playwright-style URL glob into an anchored regex string.
fn glob_to_regex(glob: &str) -> Result<String, AutomationError> {
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::from("^");
    let mut i = 0usize;
    let mut brace_depth = 0usize;

    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    // Handle `**/` matching zero or more path segments cleanly.
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        out.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        out.push_str(".*");
                        i += 2;
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '{' => {
                brace_depth += 1;
                out.push_str("(?:");
                i += 1;
            }
            '}' => {
                if brace_depth == 0 {
                    out.push_str(r"\}");
                } else {
                    brace_depth -= 1;
                    out.push(')');
                }
                i += 1;
            }
            ',' if brace_depth > 0 => {
                out.push('|');
                i += 1;
            }
            '\\' if i + 1 < chars.len() => {
                i += 1;
                out.push_str(&regex::escape(&chars[i].to_string()));
                i += 1;
            }
            c => {
                out.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }

    if brace_depth != 0 {
        return Err(AutomationError::InvalidRoutePattern {
            pattern: glob.to_owned(),
            reason: "unclosed '{' brace group in glob".to_owned(),
        });
    }

    out.push('$');
    Ok(out)
}

/// Reason a network request was aborted by a route handler.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbortReason {
    Failed,
    Aborted,
    TimedOut,
    AccessDenied,
    ConnectionRefused,
    BlockedByClient,
    Custom(String),
}

impl AbortReason {
    #[must_use]
    pub fn from_name(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "failed" => Self::Failed,
            "aborted" => Self::Aborted,
            "timedout" | "timed_out" | "timeout" => Self::TimedOut,
            "accessdenied" | "access_denied" => Self::AccessDenied,
            "connectionrefused" | "connection_refused" => Self::ConnectionRefused,
            "blockedbyclient" | "blocked_by_client" => Self::BlockedByClient,
            other => Self::Custom(other.to_owned()),
        }
    }
}

impl fmt::Display for AbortReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed => f.write_str("failed"),
            Self::Aborted => f.write_str("aborted"),
            Self::TimedOut => f.write_str("timed_out"),
            Self::AccessDenied => f.write_str("access_denied"),
            Self::ConnectionRefused => f.write_str("connection_refused"),
            Self::BlockedByClient => f.write_str("blocked_by_client"),
            Self::Custom(s) => f.write_str(s),
        }
    }
}

/// Decision returned by a route interception handler (`Fulfill`, `Abort`, or `Continue`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RouteAction {
    Fulfill {
        status: u16,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        body: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
    },
    Abort {
        reason: AbortReason,
    },
    Continue {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        override_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        override_method: Option<String>,
        #[serde(default)]
        override_headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        override_post_data: Option<Vec<u8>>,
    },
}

impl RouteAction {
    /// Construct a `Fulfill` route response from a UTF-8 body.
    #[must_use]
    pub fn fulfill_text(
        status: u16,
        content_type: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        let ct = content_type.into();
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), ct.clone());
        Self::Fulfill {
            status,
            headers,
            body: body.into().into_bytes(),
            content_type: Some(ct),
        }
    }

    /// Construct an `Abort` route action.
    #[must_use]
    pub fn abort(reason: AbortReason) -> Self {
        Self::Abort { reason }
    }

    /// Construct a pass-through `Continue` action with optional header/URL overrides.
    #[must_use]
    pub fn continue_with(
        override_url: Option<String>,
        override_headers: BTreeMap<String, String>,
    ) -> Self {
        Self::Continue {
            override_url,
            override_method: None,
            override_headers,
            override_post_data: None,
        }
    }

    /// Short label used in traces and diagnostics.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Fulfill { .. } => "fulfill",
            Self::Abort { .. } => "abort",
            Self::Continue { .. } => "continue",
        }
    }
}

/// Stable identifier for a registered network route.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RouteId(pub u64);

/// Intercepted outbound network request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkRequest {
    pub request_id: String,
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_data: Option<Vec<u8>>,
    #[serde(default = "default_resource_type")]
    pub resource_type: String,
    #[serde(default = "default_main_frame")]
    pub frame_id: String,
    #[serde(default)]
    pub timestamp_ms: u64,
}

fn default_resource_type() -> String {
    "fetch".to_owned()
}

fn default_main_frame() -> String {
    "main".to_owned()
}

/// Completed or intercepted network response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkResponse {
    pub request_id: String,
    pub url: String,
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Vec<u8>,
    #[serde(default)]
    pub timing_ms: u64,
    #[serde(default)]
    pub from_route: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborted_reason: Option<AbortReason>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

impl NetworkResponse {
    /// Return UTF-8 response body text (lossy if binary).
    #[must_use]
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Callback type for in-process Rust route handlers.
pub type RustRouteCallback = Arc<dyn Fn(&NetworkRequest) -> RouteAction + Send + Sync>;

/// Execution mode for a registered route.
#[derive(Clone)]
pub enum RouteHandler {
    /// Deterministic static action.
    Static(RouteAction),
    /// In-process Rust closure.
    Callback(RustRouteCallback),
    /// Host-managed callback (e.g. Lua 5.4 route function) resolved synchronously via
    /// pending route handoff without re-entrant backend borrows.
    HostManaged,
}

impl fmt::Debug for RouteHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Static(a) => f.debug_tuple("Static").field(a).finish(),
            Self::Callback(_) => f.write_str("Callback(<fn>)"),
            Self::HostManaged => f.write_str("HostManaged"),
        }
    }
}

/// Registered network route entry.
#[derive(Clone, Debug)]
pub struct RouteEntry {
    pub id: RouteId,
    pub pattern: UrlPattern,
    pub handler: RouteHandler,
}

/// Pending request awaiting a host-managed (Lua) route callback decision.
#[derive(Clone, Debug)]
pub struct PendingRouteRequest {
    pub pending_id: u64,
    pub route_id: RouteId,
    pub request: NetworkRequest,
}

/// Ordered network route registry matching patterns in Playwright LIFO order
/// (most recently registered route takes precedence).
#[derive(Clone, Debug, Default)]
pub struct RouteRegistry {
    next_id: u64,
    routes: Vec<RouteEntry>,
}

impl RouteRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a route matching `pattern` with `handler`.
    pub fn add_route(&mut self, pattern: UrlPattern, handler: RouteHandler) -> RouteId {
        self.next_id += 1;
        let id = RouteId(self.next_id);
        self.routes.push(RouteEntry {
            id,
            pattern,
            handler,
        });
        id
    }

    /// Unregister a previously registered route by [`RouteId`].
    pub fn remove_route(&mut self, id: RouteId) -> bool {
        let before = self.routes.len();
        self.routes.retain(|r| r.id != id);
        self.routes.len() != before
    }

    /// Match `url` against active routes in LIFO order.
    #[must_use]
    pub fn match_route(&self, url: &str) -> Option<&RouteEntry> {
        self.routes.iter().rev().find(|r| r.pattern.matches(url))
    }

    /// Return all registered routes.
    #[must_use]
    pub fn routes(&self) -> &[RouteEntry] {
        &self.routes
    }
}

/// Apply a [`RouteAction`] to `request`, invoking `upstream` when continuing.
pub fn resolve_route_action<F>(
    request: &NetworkRequest,
    action: RouteAction,
    upstream: F,
) -> (NetworkRequest, NetworkResponse)
where
    F: FnOnce(&NetworkRequest) -> NetworkResponse,
{
    match action {
        RouteAction::Fulfill {
            status,
            mut headers,
            body,
            content_type,
        } => {
            if let Some(ct) = content_type
                && !headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("content-type"))
            {
                headers.insert("content-type".to_owned(), ct);
            }
            let resp = NetworkResponse {
                request_id: request.request_id.clone(),
                url: request.url.clone(),
                status,
                headers,
                body,
                timing_ms: 0,
                from_route: true,
                aborted_reason: None,
                timestamp_ms: request.timestamp_ms,
            };
            (request.clone(), resp)
        }
        RouteAction::Abort { reason } => {
            let resp = NetworkResponse {
                request_id: request.request_id.clone(),
                url: request.url.clone(),
                status: 0,
                headers: BTreeMap::new(),
                body: Vec::new(),
                timing_ms: 0,
                from_route: true,
                aborted_reason: Some(reason),
                timestamp_ms: request.timestamp_ms,
            };
            (request.clone(), resp)
        }
        RouteAction::Continue {
            override_url,
            override_method,
            override_headers,
            override_post_data,
        } => {
            let mut effective = request.clone();
            if let Some(u) = override_url {
                effective.url = u;
            }
            if let Some(m) = override_method {
                effective.method = m;
            }
            for (k, v) in override_headers {
                effective.headers.insert(k, v);
            }
            if let Some(pd) = override_post_data {
                effective.post_data = Some(pd);
            }
            let mut resp = upstream(&effective);
            resp.from_route = true;
            (effective, resp)
        }
    }
}

// -----------------------------------------------------------------------------
// Live Page Event Stream Types (JSONL + Race-Free Compound Waiters)
// -----------------------------------------------------------------------------

/// Console log event emitted by a page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEvent {
    pub level: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Uncaught JavaScript exception event (`pageerror`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageErrorEvent {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Outbound HTTP request stream event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestEvent {
    pub request_id: String,
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    pub resource_type: String,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Inbound HTTP response stream event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseEvent {
    pub request_id: String,
    pub url: String,
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub timing_ms: u64,
    #[serde(default)]
    pub from_route: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aborted_reason: Option<AbortReason>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// File download event captured by `expect_download`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadEvent {
    pub download_id: String,
    pub url: String,
    pub suggested_filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub bytes_total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default = "default_completed")]
    pub state: String,
    #[serde(default)]
    pub timestamp_ms: u64,
}

fn default_completed() -> String {
    "completed".to_owned()
}

/// Spawned popup window/tab event captured by `expect_popup`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PopupEvent {
    pub popup_tab_id: String,
    pub opener_tab_id: String,
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Committed main-frame navigation event captured by `expect_navigation`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationEvent {
    pub tab_id: String,
    pub url: String,
    pub title: String,
    pub document_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// JavaScript dialog event (`alert`, `confirm`, `prompt`, `beforeunload`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DialogEvent {
    pub dialog_type: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_prompt: Option<String>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Unified page event delivered to race-free waiters and JSONL streams.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PageEvent {
    Console(ConsoleEvent),
    Pageerror(PageErrorEvent),
    Request(RequestEvent),
    Response(ResponseEvent),
    Download(DownloadEvent),
    Popup(PopupEvent),
    Navigation(NavigationEvent),
    Dialog(DialogEvent),
}

impl PageEvent {
    /// Return a copy with sensitive headers and URL credentials redacted.
    #[must_use]
    pub fn redacted(&self) -> Self {
        match self {
            Self::Request(req) => Self::Request(RequestEvent {
                url: redact_url(&req.url),
                headers: redact_headers(&req.headers),
                ..req.clone()
            }),
            Self::Response(resp) => Self::Response(ResponseEvent {
                url: redact_url(&resp.url),
                headers: redact_headers(&resp.headers),
                ..resp.clone()
            }),
            Self::Download(dl) => Self::Download(DownloadEvent {
                url: redact_url(&dl.url),
                ..dl.clone()
            }),
            Self::Navigation(nav) => Self::Navigation(NavigationEvent {
                url: redact_url(&nav.url),
                ..nav.clone()
            }),
            Self::Popup(pop) => Self::Popup(PopupEvent {
                url: redact_url(&pop.url),
                ..pop.clone()
            }),
            other => other.clone(),
        }
    }

    /// Serialize this event as a single-line JSONL record (redacting sensitive headers by default).
    pub fn to_jsonl(&self, redact_sensitive: bool) -> Result<String, AutomationError> {
        let value = if redact_sensitive {
            self.redacted()
        } else {
            self.clone()
        };
        serde_json::to_string(&value).map_err(|e| AutomationError::Serialization(e.to_string()))
    }
}

// -----------------------------------------------------------------------------
// Sensitive Header & URL Secret Redaction
// -----------------------------------------------------------------------------

/// Return true if an HTTP header name may carry credentials, cookies, tokens, or secrets.
#[must_use]
pub fn is_sensitive_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-auth-token"
            | "x-csrf-token"
            | "x-xsrf-token"
            | "x-session-token"
            | "x-omasium-token"
            | "www-authenticate"
            | "proxy-authenticate"
    ) || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("credential")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("cookie")
}

/// Redact all sensitive headers in a map, preserving header keys for debugging.
#[must_use]
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            if is_sensitive_header(k) {
                (k.clone(), REDACTED_PLACEHOLDER.to_owned())
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

/// Redact a URL down to its origin (`scheme://host[:port]`) with zero userinfo,
/// path, query string, or fragment.
///
/// Non-network / opaque schemes (`data:`, `blob:`, `file:`, unparseable strings)
/// return `<scheme>:[redacted]` or `[redacted]` so opaque data or local paths never leak.
#[must_use]
pub fn redact_url_origin(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(parsed) = Url::parse(trimmed) else {
        return REDACTED_PLACEHOLDER.to_owned();
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "http" | "https" | "ws" | "wss" => {
            if let Some(host) = parsed.host_str() {
                match parsed.port() {
                    Some(port) => format!("{scheme}://{host}:{port}"),
                    None => format!("{scheme}://{host}"),
                }
            } else {
                format!("{scheme}:{REDACTED_PLACEHOLDER}")
            }
        }
        "omasium" => match parsed.host_str() {
            Some(host) => format!("omasium://{host}"),
            None => format!("omasium:{REDACTED_PLACEHOLDER}"),
        },
        "about" => {
            let route = parsed.path().trim();
            if route.is_empty() {
                "about:blank".to_owned()
            } else {
                format!("about:{route}")
            }
        }
        _ => format!("{scheme}:{REDACTED_PLACEHOLDER}"),
    }
}

/// Redact a URL down to its origin and route (`scheme://host[:port]/path`),
/// unconditionally stripping any userinfo (`user:pass@`), `?query`, and `#fragment`.
///
/// Safe default for timeout errors, logs, and external-facing URL diagnostics where
/// query or redirect parameters may contain OAuth tokens, state, or secrets.
#[must_use]
pub fn redact_url_origin_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return REDACTED_PLACEHOLDER.to_owned();
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "http" | "https" | "ws" | "wss" | "omasium" => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.into()
        }
        "about" => redact_url_origin(trimmed),
        _ => format!("{scheme}:{REDACTED_PLACEHOLDER}"),
    }
}

/// Redact a URL pattern string (which may be a full URL, glob, regex, or substring)
/// so error messages never echo embedded credentials, query parameters, or fragments.
#[must_use]
pub fn redact_url_pattern(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains("://") && Url::parse(trimmed).is_ok() {
        return redact_url_origin_path(trimmed);
    }
    // Strip any query or fragment suffix from partial URLs/globs/substrings.
    let without_q_f = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if let Some((scheme, rest)) = without_q_f.split_once("://")
        && let Some((authority, tail)) = rest.split_once('/')
    {
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host_part)| host_part);
        return format!("{scheme}://{host}/{tail}");
    }
    if let Some((scheme, rest)) = without_q_f.split_once("://")
        && let Some((_, host_part)) = rest.rsplit_once('@')
    {
        return format!("{scheme}://{host_part}");
    }
    without_q_f.to_owned()
}

/// Redact URL userinfo (`user:pass@`), sensitive query parameters (`token`, `api_key`,
/// `redirect_uri`, `state`, etc.), and fragments containing tokens or secrets.
#[must_use]
pub fn redact_url(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return raw.to_owned();
    };
    let mut changed = false;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username(REDACTED_PLACEHOLDER);
        let _ = parsed.set_password(None);
        changed = true;
    }
    if parsed.query().is_some() {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                let kl = k.to_ascii_lowercase();
                let sensitive = matches!(
                    kl.as_str(),
                    "token"
                        | "access_token"
                        | "refresh_token"
                        | "id_token"
                        | "api_key"
                        | "apikey"
                        | "key"
                        | "secret"
                        | "password"
                        | "passwd"
                        | "auth"
                        | "session"
                        | "session_id"
                        | "code"
                        | "state"
                        | "nonce"
                        | "redirect"
                        | "redirect_uri"
                        | "redirect_url"
                        | "return_to"
                        | "next"
                        | "sig"
                        | "signature"
                        | "samlrequest"
                        | "samlresponse"
                        | "assertion"
                        | "jwt"
                ) || kl.contains("token")
                    || kl.contains("secret")
                    || kl.contains("password")
                    || kl.contains("redirect");
                if sensitive {
                    changed = true;
                    (k.into_owned(), REDACTED_PLACEHOLDER.to_owned())
                } else {
                    (k.into_owned(), v.into_owned())
                }
            })
            .collect();
        if changed {
            parsed.query_pairs_mut().clear().extend_pairs(pairs);
        }
    }
    if let Some(frag) = parsed.fragment() {
        let fl = frag.to_ascii_lowercase();
        if fl.contains("token")
            || fl.contains("secret")
            || fl.contains("code=")
            || fl.contains("state=")
            || fl.contains("password")
        {
            parsed.set_fragment(None);
            changed = true;
        }
    }
    if changed {
        parsed.into()
    } else {
        raw.to_owned()
    }
}
