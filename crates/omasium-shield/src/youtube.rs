//! Layer 4b: YouTube InnerTube `/youtubei/v1/player` JSON Pruning & Privacy-Preserving
//! Opt-In SponsorBlock (`BWB-1665`, `docs/shield.md` §2.5).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::types::{ShieldError, normalize_host};

/// Default SponsorBlock privacy-preserving prefix lookup endpoint.
pub const SPONSORBLOCK_API_BASE: &str = "https://sponsor.ajay.app/api/skipSegments";

/// Strictly 4 lowercase hex characters of `SHA-256(video_id)` (never transmitting full video IDs).
pub const SPONSORBLOCK_HASH_PREFIX_LEN: usize = 4;

/// YouTube InnerTube player JSON keys stripped before player parsing (`docs/shield.md` §2.5).
const YOUTUBE_AD_KEYS: &[&str] = &[
    "adPlacements",
    "playerAds",
    "adSlots",
    "adBreakHeartbeatParams",
];

/// Optional XSSI prefix sometimes prepended to YouTube JSON responses.
const XSSI_PREFIX_LF: &str = ")]}'\n";
const XSSI_PREFIX_CRLF: &str = ")]}'\r\n";

/// Summary of keys pruned from a YouTube `/youtubei/v1/player` JSON payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct YoutubePruneStats {
    pub removed_keys: Vec<String>,
    pub modified: bool,
}

/// Returns `true` if `host` belongs to YouTube (`youtube.com`, `youtu.be`, `youtube-nocookie.com`).
pub fn is_youtube_host(raw_host: &str) -> bool {
    let host = normalize_host(raw_host);
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtu.be"
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

/// Returns `true` if `raw_url` targets YouTube's InnerTube `/youtubei/v1/player` endpoint.
pub fn is_youtube_player_endpoint(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    is_youtube_host(host) && parsed.path().contains("/youtubei/v1/player")
}

/// Pure-Rust YouTube `/youtubei/v1/player` JSON response pruner (`BWB-1665`).
///
/// Strips `adPlacements`, `playerAds`, `adSlots` (and `adBreakHeartbeatParams`) from the
/// root response and any nested `playerResponse` objects while preserving `videoDetails`,
/// `streamingData`, `captions`, `chapters`, `playerConfig`, `playabilityStatus`, and other
/// non-ad player metadata untouched.
pub fn prune_youtube_player_json(
    raw_json: &str,
) -> Result<(String, YoutubePruneStats), ShieldError> {
    let (prefix, json_slice) = if let Some(rest) = raw_json.strip_prefix(XSSI_PREFIX_CRLF) {
        (XSSI_PREFIX_CRLF, rest)
    } else if let Some(rest) = raw_json.strip_prefix(XSSI_PREFIX_LF) {
        (XSSI_PREFIX_LF, rest)
    } else {
        ("", raw_json)
    };

    let mut value: Value = serde_json::from_str(json_slice)?;
    let stats = prune_youtube_player_value(&mut value);

    if !stats.modified {
        return Ok((raw_json.to_owned(), stats));
    }

    let serialized = serde_json::to_string(&value)?;
    let output = if prefix.is_empty() {
        serialized
    } else {
        format!("{prefix}{serialized}")
    };
    Ok((output, stats))
}

/// In-place `serde_json::Value` pruner for YouTube player responses.
pub fn prune_youtube_player_value(value: &mut Value) -> YoutubePruneStats {
    let mut stats = YoutubePruneStats::default();
    prune_player_object(value, &mut stats);
    stats
}

fn prune_player_object(value: &mut Value, stats: &mut YoutubePruneStats) {
    match value {
        Value::Object(map) => {
            for &key in YOUTUBE_AD_KEYS {
                if map.remove(key).is_some() {
                    stats.removed_keys.push(key.to_owned());
                    stats.modified = true;
                }
            }
            if let Some(nested) = map.get_mut("playerResponse") {
                prune_player_object(nested, stats);
            }
        }
        Value::Array(items) => {
            for item in items {
                prune_player_object(item, stats);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Opt-in Privacy-Preserving SponsorBlock (4-char lowercase SHA-256 prefix)
// ---------------------------------------------------------------------------

/// SponsorBlock segment categories supported for auto-skip and VideoLens scrubber markers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SponsorCategory {
    Sponsor,
    SelfPromo,
    Intro,
    Outro,
    Interaction,
    Preview,
    MusicOfftopic,
    Filler,
}

impl SponsorCategory {
    /// Canonical SponsorBlock API category string.
    pub const fn as_api_str(self) -> &'static str {
        match self {
            Self::Sponsor => "sponsor",
            Self::SelfPromo => "selfpromo",
            Self::Intro => "intro",
            Self::Outro => "outro",
            Self::Interaction => "interaction",
            Self::Preview => "preview",
            Self::MusicOfftopic => "music_offtopic",
            Self::Filler => "filler",
        }
    }

    /// Parse a SponsorBlock API category string.
    pub fn from_api_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sponsor" => Some(Self::Sponsor),
            "selfpromo" | "self_promo" => Some(Self::SelfPromo),
            "intro" => Some(Self::Intro),
            "outro" => Some(Self::Outro),
            "interaction" => Some(Self::Interaction),
            "preview" => Some(Self::Preview),
            "music_offtopic" => Some(Self::MusicOfftopic),
            "filler" => Some(Self::Filler),
            _ => None,
        }
    }

    /// Default categories enabled when `shield.sponsorblock = true` (`docs/shield.md` §2.5).
    pub const fn default_categories() -> &'static [Self] {
        &[Self::Sponsor, Self::SelfPromo, Self::Intro, Self::Outro]
    }
}

/// Constructed privacy-preserving SponsorBlock HTTP GET query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SponsorBlockQuery {
    /// Strictly 4 lowercase hex characters of `SHA-256(video_id)`.
    pub hash_prefix: String,
    /// Full HTTPS URL using ONLY the 4-character hash prefix (never the full video ID).
    pub url: String,
    pub categories: Vec<SponsorCategory>,
}

/// Parsed SponsorBlock segment for playback auto-skip and YouTube VideoLens scrubber bars.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SponsorSegment {
    pub uuid: String,
    pub start_secs: f64,
    pub end_secs: f64,
    pub category: SponsorCategory,
    pub action_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_duration: Option<f64>,
}

/// Compute strictly the 4-character lowercase SHA-256 hex prefix of a YouTube `video_id`.
///
/// Rejects empty or malformed video IDs containing path/query/whitespace characters.
pub fn sponsorblock_hash_prefix(video_id: &str) -> Result<String, ShieldError> {
    if !is_valid_youtube_video_id(video_id) {
        return Err(ShieldError::InvalidVideoId {
            video_id: video_id.to_owned(),
        });
    }

    let digest = Sha256::digest(video_id.as_bytes());
    let mut prefix = String::with_capacity(SPONSORBLOCK_HASH_PREFIX_LEN);
    // First 2 bytes = exactly 4 lowercase hex characters.
    for &byte in &digest[..2] {
        let _ = write!(prefix, "{byte:02x}");
    }
    debug_assert_eq!(prefix.len(), SPONSORBLOCK_HASH_PREFIX_LEN);
    Ok(prefix)
}

/// Build a privacy-preserving SponsorBlock prefix-lookup query URL.
///
/// **Privacy invariant:** The returned URL contains strictly the 4-character lowercase
/// SHA-256 hex prefix of `video_id` and NEVER includes the plaintext `video_id` or full hash.
pub fn build_sponsorblock_query(
    video_id: &str,
    categories: &[SponsorCategory],
) -> Result<SponsorBlockQuery, ShieldError> {
    build_sponsorblock_query_with_base(SPONSORBLOCK_API_BASE, video_id, categories)
}

/// Like [`build_sponsorblock_query`], allowing a custom API base URL (e.g. self-hosted mirror).
pub fn build_sponsorblock_query_with_base(
    api_base: &str,
    video_id: &str,
    categories: &[SponsorCategory],
) -> Result<SponsorBlockQuery, ShieldError> {
    let hash_prefix = sponsorblock_hash_prefix(video_id)?;
    let effective_categories: Vec<SponsorCategory> = if categories.is_empty() {
        SponsorCategory::default_categories().to_vec()
    } else {
        categories.to_vec()
    };

    let base_trimmed = api_base.trim_end_matches('/');
    let endpoint = format!("{base_trimmed}/{hash_prefix}");
    let mut url = Url::parse(&endpoint).map_err(|e| ShieldError::InvalidUrl {
        url: endpoint.clone(),
        reason: e.to_string(),
    })?;

    {
        let mut pairs = url.query_pairs_mut();
        for cat in &effective_categories {
            pairs.append_pair("category", cat.as_api_str());
        }
    }

    let url_str: String = url.into();
    debug_assert_eq!(hash_prefix.len(), SPONSORBLOCK_HASH_PREFIX_LEN);
    debug_assert!(!url_str.contains(video_id));

    Ok(SponsorBlockQuery {
        hash_prefix,
        url: url_str,
        categories: effective_categories,
    })
}

#[derive(Deserialize)]
struct RawSponsorVideoEntry {
    #[serde(rename = "videoID")]
    video_id: String,
    #[serde(default)]
    segments: Vec<RawSponsorSegment>,
}

#[derive(Deserialize)]
struct RawSponsorSegment {
    #[serde(rename = "UUID", default)]
    uuid: String,
    segment: [f64; 2],
    category: String,
    #[serde(rename = "actionType", default = "default_action_type")]
    action_type: String,
    #[serde(rename = "videoDuration", default)]
    video_duration: Option<f64>,
}

fn default_action_type() -> String {
    "skip".to_owned()
}

/// Parse a SponsorBlock hash-prefix JSON response and filter locally to `video_id`.
///
/// The server returns segments for all videos sharing the 4-char SHA-256 prefix; this function
/// matches `video_id` strictly client-side, validates segment bounds, and sorts by `start_secs`.
pub fn parse_sponsorblock_response(
    video_id: &str,
    raw_json: &str,
) -> Result<Vec<SponsorSegment>, ShieldError> {
    if !is_valid_youtube_video_id(video_id) {
        return Err(ShieldError::InvalidVideoId {
            video_id: video_id.to_owned(),
        });
    }

    let entries: Vec<RawSponsorVideoEntry> = serde_json::from_str(raw_json)?;
    let mut matched = Vec::new();

    for entry in entries {
        if entry.video_id != video_id {
            continue;
        }
        for seg in entry.segments {
            let [start, end] = seg.segment;
            if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
                continue;
            }
            let Some(category) = SponsorCategory::from_api_str(&seg.category) else {
                continue;
            };
            let video_duration = seg.video_duration.filter(|d| d.is_finite() && *d > 0.0);
            matched.push(SponsorSegment {
                uuid: seg.uuid,
                start_secs: start,
                end_secs: end,
                category,
                action_type: seg.action_type,
                video_duration,
            });
        }
    }

    matched.sort_by(|a, b| {
        a.start_secs
            .total_cmp(&b.start_secs)
            .then_with(|| a.end_secs.total_cmp(&b.end_secs))
    });
    Ok(matched)
}

/// Find the active skippable segment covering `current_secs`, if any.
pub fn segment_at_time(segments: &[SponsorSegment], current_secs: f64) -> Option<&SponsorSegment> {
    if !current_secs.is_finite() || current_secs < 0.0 {
        return None;
    }
    segments.iter().find(|seg| {
        seg.action_type == "skip" && current_secs >= seg.start_secs && current_secs < seg.end_secs
    })
}

fn is_valid_youtube_video_id(video_id: &str) -> bool {
    !video_id.is_empty()
        && video_id.len() <= 64
        && video_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
