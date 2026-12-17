//! Shared types, configuration, and errors for `omasium-shield`.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Per-host or global Shield posture (`docs/shield.md` §3 & §5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldMode {
    /// All Shield filtering and hygiene rules are bypassed for the host.
    Off,
    /// Balanced default protection: ads, trackers, cookie banners, surrogates,
    /// CNAME uncloaking, and standard Chrome UA without aggressive farbling.
    #[default]
    Standard,
    /// Heightened protection: stricter third-party blocking and session farbling.
    Strict,
}

impl ShieldMode {
    /// Canonical lowercase string form matching CLI, Lua config, and SQLite.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Standard => "standard",
            Self::Strict => "strict",
        }
    }

    /// Parse a case-insensitive posture string (`"off"`, `"standard"`, `"strict"`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "standard" => Some(Self::Standard),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }

    /// Returns `true` if Shield protections are enabled (`Standard` or `Strict`).
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

impl fmt::Display for ShieldMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which layer of the six-layer defense pipeline handled a request or page event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShieldLayer {
    /// Layer 1: tracking parameter stripping, bounce-tracker debounce, HTTPS-First.
    UrlHygiene,
    /// Layer 2: network request cancelled by `adblock-rust`.
    NetworkBlock,
    /// Layer 2: network request fulfilled with an in-memory 0 ms `$redirect` surrogate.
    RedirectSurrogate,
    /// Layer 2: `$csp` header injected on a document/subdocument response.
    CspInject,
    /// Layer 3: first-party subdomain uncloaked via CNAME and matched as a tracker.
    CnameUncloak,
    /// Layer 4: pre-parse JS scriptlet injected at `OnContextCreated`.
    Scriptlet,
    /// Layer 4: YouTube InnerTube `/youtubei/v1/player` JSON ad payload pruned.
    YoutubePrune,
    /// Layer 4: opt-in privacy-preserving SponsorBlock segment skip.
    SponsorBlock,
    /// Layer 5: CSS/procedural cosmetic hiding or Element Zapper rule.
    Cosmetic,
    /// Layer 6: anti-fingerprinting / UA / cookie partitioning / farbling policy.
    AntiFingerprint,
}

impl ShieldLayer {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UrlHygiene => "url_hygiene",
            Self::NetworkBlock => "network_block",
            Self::RedirectSurrogate => "redirect_surrogate",
            Self::CspInject => "csp_inject",
            Self::CnameUncloak => "cname_uncloak",
            Self::Scriptlet => "scriptlet",
            Self::YoutubePrune => "youtube_prune",
            Self::SponsorBlock => "sponsorblock",
            Self::Cosmetic => "cosmetic",
            Self::AntiFingerprint => "anti_fingerprint",
        }
    }
}

impl fmt::Display for ShieldLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single entry in a tab's live blocked-request log (`docs/shield.md` §3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedEntry {
    pub host: String,
    pub url: String,
    pub resource_type: String,
    pub matched_rule: Option<String>,
    pub layer: ShieldLayer,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cname_target: Option<String>,
}

/// Per-tab Shield summary rendered in the Right Panel's `About` tab and CLI status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabShieldStatus {
    pub tab_id: String,
    pub host: String,
    pub mode: ShieldMode,
    pub blocked_count: u64,
    pub recent_blocks: Vec<BlockedEntry>,
    /// True when Shield is explicitly lowered (`Off`) on this host (`docs/shield.md` §3).
    pub show_lowered_indicator: bool,
}

/// Decision returned by Layer 2 lock-free `check_network_request()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetworkDecision {
    /// Permit the request normally.
    Allow,
    /// Cancel the request (`RV_CANCEL`) before network fetch or Blink parsing.
    Cancel,
    /// Fulfill the request immediately with a `200 OK` in-memory 0 ms surrogate.
    RedirectSurrogate { mime: String, body: Vec<u8> },
    /// Permit the document/subdocument request and inject the returned `$csp` header directives.
    InjectCsp(String),
}

impl NetworkDecision {
    /// Returns `true` when the request was blocked or replaced by a surrogate.
    pub const fn is_blocked_or_redirected(&self) -> bool {
        matches!(self, Self::Cancel | Self::RedirectSurrogate { .. })
    }
}

/// Detailed result from evaluating a network request through Layers 2 and 3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkEvaluation {
    pub decision: NetworkDecision,
    pub matched_rule: Option<String>,
    /// If a `$removeparam` rule rewrote the URL on an allowed request, contains the cleaned URL.
    pub rewritten_url: Option<String>,
    pub layer: Option<ShieldLayer>,
    /// Canonical CNAME target if Layer 3 uncloaking produced the match.
    pub cname_target: Option<String>,
}

impl NetworkEvaluation {
    pub const fn allow() -> Self {
        Self {
            decision: NetworkDecision::Allow,
            matched_rule: None,
            rewritten_url: None,
            layer: None,
            cname_target: None,
        }
    }
}

/// Runtime Shield configuration mirroring `omasium-config::ShieldConfig` (`docs/shield.md` §5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShieldConfig {
    pub mode: ShieldMode,
    pub cookie_banners: bool,
    pub cname_uncloak: bool,
    pub debounce: bool,
    pub strip_params: bool,
    pub https_upgrade: bool,
    pub sponsorblock: bool,
    pub lists: Vec<String>,
    pub custom_filters: String,
}

impl Default for ShieldConfig {
    fn default() -> Self {
        Self {
            mode: ShieldMode::Standard,
            cookie_banners: true,
            cname_uncloak: true,
            debounce: true,
            strip_params: true,
            https_upgrade: true,
            sponsorblock: false,
            lists: vec![
                "easylist".to_owned(),
                "easyprivacy".to_owned(),
                "ublock-filters".to_owned(),
                "ublock-quick-fixes".to_owned(),
                "brave-unbreak".to_owned(),
                "fanboy-cookie".to_owned(),
            ],
            custom_filters: "~/.config/omasium/shield/custom-filters.txt".to_owned(),
        }
    }
}

/// Errors returned by `omasium-shield` operations.
#[derive(Debug, Error)]
pub enum ShieldError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("failed to deserialize .dat engine snapshot: {0}")]
    SnapshotDeserialize(String),

    #[error("invalid SHA-256 digest: expected {expected}, got {actual}")]
    Sha256Mismatch { expected: String, actual: String },

    #[error("invalid filter update HTTP status {status} for list '{list_id}'")]
    InvalidUpdateStatus { list_id: String, status: u16 },

    #[error("filter list update payload is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),

    #[error("invalid JSON payload: {0}")]
    InvalidJson(#[from] serde_json::Error),

    #[error("invalid URL '{url}': {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("invalid host '{host}': {reason}")]
    InvalidHost { host: String, reason: String },

    #[error("invalid CSS selector '{selector}': {reason}")]
    InvalidSelector { selector: String, reason: String },

    #[error("invalid YouTube video ID '{video_id}'")]
    InvalidVideoId { video_id: String },

    #[error("custom-filters.txt path is not configured")]
    CustomFiltersNotConfigured,
}

/// Normalize a host or URL into a canonical lowercase hostname without port or trailing dot.
pub fn normalize_host(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    if trimmed.contains("://")
        && let Ok(parsed) = url::Url::parse(trimmed)
        && let Some(host) = parsed.host_str()
    {
        return strip_brackets_and_dot(host);
    }

    // Handle bracketed IPv6 with optional port: `[::1]:8080`
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return rest[..end].to_ascii_lowercase();
    }

    // Strip any path/query suffix if passed a bare `host/path`
    let authority = trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed);

    // Strip port only if there is a single colon (IPv6 literals contain multiple colons)
    let host_part = if authority.matches(':').count() == 1 {
        authority.split(':').next().unwrap_or(authority)
    } else {
        authority
    };

    strip_brackets_and_dot(host_part)
}

fn strip_brackets_and_dot(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Current Unix epoch time in milliseconds.
pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

static TMP_FILE_NONCE: AtomicU64 = AtomicU64::new(1);

/// Monotonic per-process nonce for collision-free atomic temp file writes.
pub(crate) fn next_tmp_nonce() -> u64 {
    TMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed)
}
