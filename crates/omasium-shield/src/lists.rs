//! Filter list catalog, embedded bootstrap rulesets, privacy-preserving ETag/SHA-256
//! update helpers, and `.dat` binary engine snapshot persistence (`BWB-1659`).

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use adblock::Engine;
use adblock::lists::{FilterSet, ParseOptions};
use adblock::resources::Resource;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fingerprint::STANDARD_CHROME_LINUX_UA;
use crate::types::ShieldError;

/// Static specification of a curated default filter list (`docs/shield.md` §4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CuratedListSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub default_url: &'static str,
    pub is_cookie_list: bool,
    pub bootstrap_rules: &'static str,
}

/// Curated default filter lists shipped in `Standard` mode (`docs/shield.md` §4).
pub const CURATED_LISTS: &[CuratedListSpec] = &[
    CuratedListSpec {
        id: "easylist",
        name: "EasyList",
        default_url: "https://easylist.to/easylist/easylist.txt",
        is_cookie_list: false,
        bootstrap_rules: BOOTSTRAP_EASYLIST,
    },
    CuratedListSpec {
        id: "easyprivacy",
        name: "EasyPrivacy",
        default_url: "https://easylist.to/easylist/easyprivacy.txt",
        is_cookie_list: false,
        bootstrap_rules: BOOTSTRAP_EASYPRIVACY,
    },
    CuratedListSpec {
        id: "ublock-filters",
        name: "uBlock Filters",
        default_url: "https://ublockorigin.github.io/uAssets/filters/filters.txt",
        is_cookie_list: false,
        bootstrap_rules: BOOTSTRAP_UBLOCK_FILTERS,
    },
    CuratedListSpec {
        id: "ublock-quick-fixes",
        name: "uBlock Quick Fixes",
        default_url: "https://ublockorigin.github.io/uAssets/filters/quick-fixes.txt",
        is_cookie_list: false,
        bootstrap_rules: BOOTSTRAP_UBLOCK_QUICK_FIXES,
    },
    CuratedListSpec {
        id: "brave-unbreak",
        name: "Brave Unbreak",
        default_url: "https://raw.githubusercontent.com/brave/adblock-lists/master/brave-unbreak.txt",
        is_cookie_list: false,
        bootstrap_rules: BOOTSTRAP_BRAVE_UNBREAK,
    },
    CuratedListSpec {
        id: "fanboy-cookie",
        name: "Fanboy Cookie List",
        default_url: "https://secure.fanboy.co.nz/fanboy-cookiemonster.txt",
        is_cookie_list: true,
        bootstrap_rules: BOOTSTRAP_FANBOY_COOKIE,
    },
];

/// Lightweight embedded EasyList bootstrap rules for out-of-the-box blocking and tests.
pub const BOOTSTRAP_EASYLIST: &str = r#"! Title: Omasium Bootstrap EasyList
||doubleclick.net^
||googlesyndication.com^
||pagead2.googlesyndication.com^
||adservice.google.com^
||adnxs.com^
||adsrvr.org^
||criteo.com^
||outbrain.com^
||taboola.com^
||ads.example.net^
||ads.example.com/pixel.gif$image,redirect=1x1.gif
||ads.example.com/styles.css$stylesheet,redirect=noopcss
||ads.example.com/sdk.js$script,redirect=noopjs
||ads.example.com/beacon$xmlhttprequest,redirect=nooptext
##.ad-banner
##.ad-slot
##.sponsored-box
###sponsored-sidebar
example.com##.promo-banner
"#;

/// Lightweight embedded EasyPrivacy bootstrap rules.
pub const BOOTSTRAP_EASYPRIVACY: &str = r#"! Title: Omasium Bootstrap EasyPrivacy
||www.googletagmanager.com/gtag/js$script,redirect=noop-gtag
||www.google-analytics.com/analytics.js$script,redirect=noop-gtag
||google-analytics.com/collect^
||connect.facebook.net/en_US/fbevents.js$script,redirect=noopjs
||bat.bing.com^
||scorecardresearch.com^
||hotjar.com^
||mixpanel.com^
||segment.io^
||vendor-tracker.net^
||cloaked-analytics.net^
||telemetry.tracker.example^$ping
||shop.example^$removeparam=ref_tracker
"#;

/// Lightweight embedded uBlock Filters bootstrap rules (`$csp`, scriptlets, procedural cosmetics).
pub const BOOTSTRAP_UBLOCK_FILTERS: &str = r#"! Title: Omasium Bootstrap uBlock Filters
||popunder-demo.example^$csp=script-src 'self'
||inline-ads.example^$csp=script-src 'self' 'unsafe-eval'
anti-adblock.example##+js(abort-on-property-read, adBlockDetected)
anti-adblock.example##+js(abort-current-script, document.createElement, adblock)
anti-adblock.example##+js(set-constant, canRunAds, true)
feed.example##article:has-text(Sponsored)
reddit.example##shreddit-ad-post:upward(1)
cards.example##.card:matches-css(background-color: rgb(255, 255, 0))
promo.example##.nag-modal:remove()
"#;

/// Lightweight embedded uBlock Quick Fixes bootstrap rules (including YouTube ad/telemetry surrogates).
pub const BOOTSTRAP_UBLOCK_QUICK_FIXES: &str = r#"! Title: Omasium Bootstrap uBlock Quick Fixes
||youtube.com/api/stats/ads$redirect=nooptext
||youtube.com/pagead/$redirect=noopjs
||doubleclick.net/pagead/id$xmlhttprequest,redirect=nooptext
youtube.com##+js(json-prune, adPlacements playerAds adSlots)
youtube.com##+js(set-constant, ytInitialPlayerResponse.adPlacements, undefined)
youtube.com##ytd-ad-slot-renderer
youtube.com###player-ads
"#;

/// Lightweight embedded Brave Unbreak compatibility rules (`docs/shield.md` §6).
pub const BOOTSTRAP_BRAVE_UNBREAK: &str = r#"! Title: Omasium Bootstrap Brave Unbreak
@@||js.stripe.com^
@@||checkout.stripe.com^
@@||m.stripe.network^
@@||github.com^$document
@@||accounts.google.com^$document
@@||challenges.cloudflare.com^
"#;

/// Lightweight embedded Fanboy Cookie / EU consent banner rules (`cookie_banners = true`).
pub const BOOTSTRAP_FANBOY_COOKIE: &str = r#"! Title: Omasium Bootstrap Fanboy Cookie
##.cookie-consent-banner
##.cookie-banner
###onetrust-banner-sdk
###CybotCookiebotDialog
###didomi-popup
##.qc-cmp2-container
"#;

/// Raw text source of a single filter list ready for compilation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterListSource {
    pub id: String,
    pub title: Option<String>,
    pub text: String,
}

/// Persisted or inspectable metadata for a configured filter list (`omasium shield lists list`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterListMetadata {
    pub id: String,
    pub name: String,
    pub url: String,
    pub etag: Option<String>,
    pub sha256: Option<String>,
    pub updated_at_ms: Option<u64>,
    pub rule_count: usize,
    pub enabled: bool,
}

/// Privacy-preserving HTTPS request specification for background filter list updates (`docs/shield.md` §4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterListUpdateRequest {
    pub list_id: String,
    pub url: String,
    /// HTTP headers to send (`If-None-Match`, standard generic `User-Agent`, no cookies/IDs).
    pub headers: Vec<(String, String)>,
    pub send_cookies: bool,
    pub expected_sha256: Option<String>,
}

/// HTTP response payload passed to [`validate_filter_list_update`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterListUpdateResponse {
    pub status_code: u16,
    pub etag: Option<String>,
    pub body: Option<Vec<u8>>,
}

/// Result of verifying an ETag/SHA-256 filter list update response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterListUpdateOutcome {
    /// Server returned `304 Not Modified`; existing cached list remains current.
    NotModified,
    /// Server returned `200 OK` and SHA-256 verification (when expected) succeeded.
    Updated {
        text: String,
        etag: Option<String>,
        sha256: String,
        rule_count: usize,
    },
}

/// Look up a curated built-in filter list specification by ID.
pub fn curated_list_spec(id: &str) -> Option<&'static CuratedListSpec> {
    let key = id.trim().to_ascii_lowercase();
    CURATED_LISTS.iter().find(|spec| spec.id == key)
}

/// Return metadata descriptors for all curated lists with enabled flags matching `enabled_ids`.
pub fn default_list_metadata(
    enabled_ids: &[String],
    cookie_banners: bool,
) -> Vec<FilterListMetadata> {
    CURATED_LISTS
        .iter()
        .map(|spec| {
            let requested = enabled_ids
                .iter()
                .any(|id| id.eq_ignore_ascii_case(spec.id));
            let enabled = requested && (!spec.is_cookie_list || cookie_banners);
            FilterListMetadata {
                id: spec.id.to_owned(),
                name: spec.name.to_owned(),
                url: spec.default_url.to_owned(),
                etag: None,
                sha256: Some(compute_sha256_hex(spec.bootstrap_rules.as_bytes())),
                updated_at_ms: None,
                rule_count: count_effective_rules(spec.bootstrap_rules),
                enabled,
            }
        })
        .collect()
}

/// Build a zero-telemetry HTTPS update request with `If-None-Match` (when `etag` is known)
/// and zero cookies or unique client identifiers.
pub fn build_update_request(
    list_id: &str,
    url: &str,
    etag: Option<&str>,
    expected_sha256: Option<&str>,
) -> FilterListUpdateRequest {
    let mut headers = vec![
        ("User-Agent".to_owned(), STANDARD_CHROME_LINUX_UA.to_owned()),
        ("Accept".to_owned(), "text/plain,*/*;q=0.8".to_owned()),
    ];
    if let Some(tag) = etag.map(str::trim).filter(|t| !t.is_empty()) {
        headers.push(("If-None-Match".to_owned(), tag.to_owned()));
    }
    FilterListUpdateRequest {
        list_id: list_id.to_owned(),
        url: url.to_owned(),
        headers,
        send_cookies: false,
        expected_sha256: expected_sha256.map(|s| s.trim().to_ascii_lowercase()),
    }
}

/// Verify an HTTP filter list update response (handling `304 Not Modified`, `200 OK`,
/// optional SHA-256 integrity verification, and UTF-8 validation).
pub fn validate_filter_list_update(
    request: &FilterListUpdateRequest,
    response: &FilterListUpdateResponse,
) -> Result<FilterListUpdateOutcome, ShieldError> {
    match response.status_code {
        304 => Ok(FilterListUpdateOutcome::NotModified),
        200 => {
            let bytes = response.body.as_deref().unwrap_or(&[]);
            let actual_sha256 = compute_sha256_hex(bytes);
            if let Some(expected) = request.expected_sha256.as_deref() {
                verify_sha256_hex(bytes, expected)?;
            }
            let text = String::from_utf8(bytes.to_vec())?;
            let rule_count = count_effective_rules(&text);
            Ok(FilterListUpdateOutcome::Updated {
                text,
                etag: response.etag.clone(),
                sha256: actual_sha256,
                rule_count,
            })
        }
        status => Err(ShieldError::InvalidUpdateStatus {
            list_id: request.list_id.clone(),
            status,
        }),
    }
}

/// Compute lowercase hex-encoded SHA-256 digest of `bytes`.
pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Verify that `bytes` matches `expected_hex` (case-insensitive SHA-256 hex digest).
pub fn verify_sha256_hex(bytes: &[u8], expected_hex: &str) -> Result<(), ShieldError> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    let actual = compute_sha256_hex(bytes);
    if actual != expected {
        return Err(ShieldError::Sha256Mismatch { expected, actual });
    }
    Ok(())
}

/// Count non-empty, non-comment filter lines in an ABP/uBO filter list.
pub fn count_effective_rules(text: &str) -> usize {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('!') && !line.starts_with('['))
        .count()
}

/// Load enabled filter lists from `lists_dir` (falling back to embedded bootstrap rules when
/// on-disk cached `.txt` files are not yet present), plus optional `custom-filters.txt`.
pub fn load_filter_sources(
    lists_dir: Option<&Path>,
    enabled_lists: &[String],
    cookie_banners: bool,
    custom_filters_path: Option<&Path>,
) -> Result<Vec<FilterListSource>, ShieldError> {
    let mut sources = Vec::new();

    for raw_id in enabled_lists {
        let id = raw_id.trim().to_ascii_lowercase();
        if id.is_empty() {
            continue;
        }
        let spec = curated_list_spec(&id);
        if let Some(spec) = spec
            && spec.is_cookie_list
            && !cookie_banners
        {
            continue;
        }

        let disk_text = if let Some(dir) = lists_dir {
            let candidate = dir.join(format!("{id}.txt"));
            if candidate.exists() {
                Some(fs::read_to_string(&candidate)?)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(text) = disk_text {
            sources.push(FilterListSource {
                id: id.clone(),
                title: spec.map(|s| s.name.to_owned()),
                text,
            });
        } else if let Some(spec) = spec {
            sources.push(FilterListSource {
                id: spec.id.to_owned(),
                title: Some(spec.name.to_owned()),
                text: spec.bootstrap_rules.to_owned(),
            });
        }
    }

    if let Some(custom_path) = custom_filters_path
        && custom_path.exists()
    {
        let custom_text = fs::read_to_string(custom_path)?;
        sources.push(FilterListSource {
            id: "custom-filters".to_owned(),
            title: Some("Custom Filters".to_owned()),
            text: custom_text,
        });
    }

    Ok(sources)
}

/// Compile a fresh `adblock::Engine` from filter sources and install in-memory resources.
///
/// Setting `debug_rules = true` retains original `raw_line` strings inside the compiled engine
/// and `.dat` snapshots so the live blocked-request log can show the exact matched rule.
pub fn compile_engine(
    sources: &[FilterListSource],
    resources: Vec<Resource>,
    debug_rules: bool,
) -> Engine {
    let mut filter_set = FilterSet::new(debug_rules);
    for source in sources {
        filter_set.add_filter_list(source.text.clone(), ParseOptions::default());
    }
    let mut engine = Engine::new_with_filter_set(filter_set);
    engine.use_resources(resources);
    engine
}

/// Serialize a compiled `adblock::Engine` into its binary `.dat` snapshot format.
pub fn serialize_engine_dat(engine: &Engine) -> Vec<u8> {
    engine.serialize()
}

/// Deserialize a compiled `adblock::Engine` from a `.dat` snapshot and attach in-memory resources.
pub fn deserialize_engine_dat(
    bytes: &[u8],
    resources: Vec<Resource>,
) -> Result<Engine, ShieldError> {
    let mut engine = Engine::default();
    engine
        .deserialize(bytes)
        .map_err(|e| ShieldError::SnapshotDeserialize(e.to_string()))?;
    engine.use_resources(resources);
    Ok(engine)
}

/// Atomically persist an `Engine` binary snapshot (`engine.dat`) to disk via temp-file + rename.
pub fn save_engine_snapshot(path: &Path, engine: &Engine) -> Result<usize, ShieldError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let bytes = serialize_engine_dat(engine);
    let len = bytes.len();

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("engine.dat");
    let tmp_name = format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        crate::types::next_tmp_nonce()
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, &bytes)?;
    fs::rename(&tmp_path, path)?;
    Ok(len)
}

/// Load a pre-compiled `Engine` binary snapshot (`engine.dat`) from disk and attach resources.
pub fn load_engine_snapshot(path: &Path, resources: Vec<Resource>) -> Result<Engine, ShieldError> {
    let bytes = fs::read(path)?;
    deserialize_engine_dat(&bytes, resources)
}
