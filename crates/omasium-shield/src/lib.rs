//! Native Rust Shield (`omasium-shield`) backed by Brave's `adblock-rust` and `arc-swap`
//! (`BWB-1658`, `BWB-1659`, `BWB-1660`, `BWB-1661`, `BWB-1665`, `docs/shield.md`).
//!
//! # Architecture
//! - **Shared lock-free engine:** Single `ArcSwap<adblock::Engine>` shared across all tabs,
//!   browser IO threads, and renderers, with binary `.dat` snapshots (`< 20 ms` cold load)
//!   and atomic zero-lock hot swaps (`Shield::swap_engine`).
//! - **Six-layer defense pipeline:**
//!   1. **Layer 1 (`url_hygiene`)**: Tracking parameter stripping (`utm_*`, `fbclid`, `gclid`,
//!      `msclkid`, `mc_cid`, `mc_eid`, `igshid`...), bounce-tracker debouncing
//!      (`l.facebook.com`, `out.reddit.com`, `safelinks.protection.outlook.com`, `t.co`), and
//!      HTTPS-First upgrade strictly exempting `localhost`, `127.0.0.1`, `::1`, private LAN
//!      RFC1918 IPs, `*.local`, and `*.ts.net`.
//!   2. **Layer 2 (`Shield::check_network_request`, `resources`)**: Lock-free network blocking,
//!      in-memory 0 ms `$redirect` surrogates (`noopjs`, `1x1.gif`, `noop-gtag`, `nooptext`,
//!      `noopcss`), and `$csp` header injection.
//!   3. **Layer 3 (`cname`)**: Bounded LRU+TTL async DNS CNAME uncloaking cache behind a
//!      mockable [`CnameResolver`] trait (plus real Linux RFC 1035 UDP resolver), probing
//!      only 3rd-level+ subdomains and matching canonical CNAME targets against `adblock-rust`.
//!   4. **Layer 4 (`scriptlets`, `youtube`)**: Pre-parse scriptlet payloads (`set-constant`,
//!      `abort-on-property-read`, `abort-current-script`, `json-prune`), pure-Rust YouTube
//!      `/youtubei/v1/player` JSON pruner, and opt-in privacy-preserving SponsorBlock strictly
//!      sending a 4-character lowercase SHA-256 video ID prefix.
//!   5. **Layer 5 (`cosmetics`)**: Zero-flash domain CSS hiding (`url_cosmetic_resources`),
//!      incremental generic hiding (`hidden_class_id_selectors`), procedural selector
//!      detection, and 1-click Element Zapper (`zap_selector` + one-step undo + hot rebuild).
//!   6. **Layer 6 (`fingerprint`)**: Pragmatic `Standard` vs `Strict` anti-fingerprinting
//!      policy with standard Chrome Linux UA (never `"Omasium/1.0"`), 3rd-party cookie/storage
//!      partitioning, WebRTC local-IP guard, and optional session farbling seed.

pub mod cname;
pub mod cosmetics;
pub mod fingerprint;
pub mod lists;
pub mod resources;
pub mod scriptlets;
pub mod types;
pub mod url_hygiene;
pub mod youtube;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use adblock::Engine;
use adblock::request::{Request, RequestType};
use adblock::resources::Resource;
use arc_swap::{ArcSwap, Guard};
use parking_lot::{Mutex, RwLock};
use url::Url;

pub use crate::cname::{
    CnameBlockMatch, CnameCache, CnameCacheConfig, CnameError, CnameLookupState, CnameRecord,
    CnameResolver, CnameUncloaker, SystemUdpCnameResolver, encode_cname_query,
    is_cname_uncloak_candidate, parse_cname_response, parse_resolv_conf_nameservers,
    rewrite_url_host,
};
pub use crate::cosmetics::{
    CosmeticBundle, ElementZapper, IncrementalCosmeticUpdate, ProceduralRule, ZapEntry,
    build_hide_stylesheet, cosmetic_resources_for_url, detect_procedural_selector,
    format_allow_host_rule, format_zapper_rule, incremental_hidden_selectors,
    procedural_evaluator_script,
};
pub use crate::fingerprint::{
    AntiFingerprintPolicy, CookieStoragePolicy, FarblingConfig, FarblingLevel,
    STANDARD_CHROME_LINUX_UA, WebRtcIpPolicy, derive_domain_farbling_token,
    derive_farbling_noise_unit, is_standard_chrome_linux_ua,
};
pub use crate::lists::{
    BOOTSTRAP_BRAVE_UNBREAK, BOOTSTRAP_EASYLIST, BOOTSTRAP_EASYPRIVACY, BOOTSTRAP_FANBOY_COOKIE,
    BOOTSTRAP_UBLOCK_FILTERS, BOOTSTRAP_UBLOCK_QUICK_FIXES, CURATED_LISTS, CuratedListSpec,
    FilterListMetadata, FilterListSource, FilterListUpdateOutcome, FilterListUpdateRequest,
    FilterListUpdateResponse, build_update_request, compile_engine, compute_sha256_hex,
    count_effective_rules, curated_list_spec, default_list_metadata, deserialize_engine_dat,
    load_engine_snapshot, load_filter_sources, save_engine_snapshot, serialize_engine_dat,
    validate_filter_list_update, verify_sha256_hex,
};
pub use crate::resources::{
    NOOP_GTAG_BODY, NOOP_HTML_BODY, NOOP_JS_BODY, NOOP_JSON_BODY, SurrogatePayload,
    TRANSPARENT_1X1_GIF, builtin_resources, decode_redirect_data_url, lookup_builtin_surrogate,
};
pub use crate::scriptlets::{
    PreParseScriptletBundle, ScriptletCall, build_pre_parse_payload, scriptlets_for_url,
};
pub use crate::types::{
    BlockedEntry, NetworkDecision, NetworkEvaluation, ShieldConfig, ShieldError, ShieldLayer,
    ShieldMode, TabShieldStatus, normalize_host, now_unix_ms,
};
pub use crate::url_hygiene::{
    UrlHygieneConfig, UrlHygieneResult, clean_url, debounce_redirect_url, is_https_upgrade_exempt,
    is_tracking_param, strip_tracking_params, upgrade_https,
};
pub use crate::youtube::{
    SPONSORBLOCK_API_BASE, SPONSORBLOCK_HASH_PREFIX_LEN, SponsorBlockQuery, SponsorCategory,
    SponsorSegment, YoutubePruneStats, build_sponsorblock_query,
    build_sponsorblock_query_with_base, is_youtube_host, is_youtube_player_endpoint,
    parse_sponsorblock_response, prune_youtube_player_json, prune_youtube_player_value,
    segment_at_time, sponsorblock_hash_prefix,
};

/// Maximum number of recent blocked-request log entries retained per tab.
const MAX_TAB_LOG_ENTRIES: usize = 512;

#[derive(Debug, Default)]
struct TabBlockedLog {
    total_count: u64,
    entries: VecDeque<BlockedEntry>,
}

/// Shared native Rust Shield coordinator owning the lock-free `ArcSwap<adblock::Engine>`,
/// per-host posture overrides, per-tab blocked-request logs, CNAME uncloaker, and Element Zapper.
pub struct Shield {
    engine: Arc<ArcSwap<Engine>>,
    config: RwLock<ShieldConfig>,
    default_mode_atomic: AtomicU8,
    has_host_overrides: AtomicBool,
    has_host_allowlist: AtomicBool,
    host_overrides: RwLock<HashMap<String, ShieldMode>>,
    /// Map of `first_party_host` -> set of explicitly allowed third-party hosts.
    host_allowlist: RwLock<HashMap<String, HashSet<String>>>,
    tab_logs: RwLock<HashMap<String, TabBlockedLog>>,
    cname_uncloaker: RwLock<Option<Arc<CnameUncloaker>>>,
    zapper: Mutex<ElementZapper>,
    base_sources: RwLock<Vec<FilterListSource>>,
    resources: Vec<Resource>,
    debug_rules: bool,
}

impl Shield {
    /// Construct a Shield loaded with the embedded curated bootstrap ruleset (EasyList,
    /// EasyPrivacy, uBlock Filters, uBlock Quick Fixes, Brave Unbreak, Fanboy Cookie)
    /// and all in-memory `$redirect` surrogates and pre-parse scriptlets.
    pub fn with_builtin_rules() -> Self {
        let config = ShieldConfig::default();
        let sources = load_filter_sources(None, &config.lists, config.cookie_banners, None)
            .unwrap_or_default();
        Self::from_sources(config, sources, None, true)
    }

    /// Construct a Shield from explicit filter sources and optional `custom-filters.txt` path.
    pub fn from_sources(
        config: ShieldConfig,
        mut base_sources: Vec<FilterListSource>,
        custom_filters_path: Option<PathBuf>,
        debug_rules: bool,
    ) -> Self {
        let resources = builtin_resources();
        let mut all_sources = base_sources.clone();
        if let Some(custom_path) = custom_filters_path.as_deref()
            && custom_path.exists()
            && let Ok(text) = std::fs::read_to_string(custom_path)
        {
            all_sources.push(FilterListSource {
                id: "custom-filters".to_owned(),
                title: Some("Custom Filters".to_owned()),
                text,
            });
        }
        // Keep base_sources distinct from custom-filters so hot rebuilds re-read custom-filters.
        base_sources.retain(|s| s.id != "custom-filters");

        let engine = compile_engine(&all_sources, resources.clone(), debug_rules);
        Self::from_engine(
            engine,
            config,
            base_sources,
            custom_filters_path,
            resources,
            debug_rules,
        )
    }

    /// Construct a Shield directly from a pre-compiled `.dat` snapshot byte slice.
    pub fn from_snapshot_bytes(
        snapshot_bytes: &[u8],
        config: ShieldConfig,
        custom_filters_path: Option<PathBuf>,
    ) -> Result<Self, ShieldError> {
        let resources = builtin_resources();
        let engine = deserialize_engine_dat(snapshot_bytes, resources.clone())?;
        let base_sources = load_filter_sources(None, &config.lists, config.cookie_banners, None)
            .unwrap_or_default();
        Ok(Self::from_engine(
            engine,
            config,
            base_sources,
            custom_filters_path,
            resources,
            true,
        ))
    }

    /// Fast cold-start loader: loads `snapshot_path` (`engine.dat`) when valid, otherwise
    /// compiles from `lists_dir` / embedded bootstrap rules + `custom_filters_path`.
    pub fn from_snapshot_or_compile(
        snapshot_path: Option<&Path>,
        lists_dir: Option<&Path>,
        custom_filters_path: Option<PathBuf>,
        config: ShieldConfig,
        debug_rules: bool,
    ) -> Result<Self, ShieldError> {
        let resources = builtin_resources();
        let base_sources =
            load_filter_sources(lists_dir, &config.lists, config.cookie_banners, None)?;

        if let Some(snap_path) = snapshot_path
            && snap_path.exists()
            && let Ok(engine) = load_engine_snapshot(snap_path, resources.clone())
        {
            return Ok(Self::from_engine(
                engine,
                config,
                base_sources,
                custom_filters_path,
                resources,
                debug_rules,
            ));
        }

        let mut all_sources = base_sources.clone();
        if let Some(custom_path) = custom_filters_path.as_deref()
            && custom_path.exists()
        {
            let text = std::fs::read_to_string(custom_path)?;
            all_sources.push(FilterListSource {
                id: "custom-filters".to_owned(),
                title: Some("Custom Filters".to_owned()),
                text,
            });
        }
        let engine = compile_engine(&all_sources, resources.clone(), debug_rules);
        Ok(Self::from_engine(
            engine,
            config,
            base_sources,
            custom_filters_path,
            resources,
            debug_rules,
        ))
    }

    fn from_engine(
        engine: Engine,
        config: ShieldConfig,
        base_sources: Vec<FilterListSource>,
        custom_filters_path: Option<PathBuf>,
        resources: Vec<Resource>,
        debug_rules: bool,
    ) -> Self {
        let mode_byte = mode_to_u8(config.mode);
        Self {
            engine: Arc::new(ArcSwap::from_pointee(engine)),
            config: RwLock::new(config),
            default_mode_atomic: AtomicU8::new(mode_byte),
            has_host_overrides: AtomicBool::new(false),
            has_host_allowlist: AtomicBool::new(false),
            host_overrides: RwLock::new(HashMap::new()),
            host_allowlist: RwLock::new(HashMap::new()),
            tab_logs: RwLock::new(HashMap::new()),
            cname_uncloaker: RwLock::new(None),
            zapper: Mutex::new(ElementZapper::new(custom_filters_path)),
            base_sources: RwLock::new(base_sources),
            resources,
            debug_rules,
        }
    }

    // -----------------------------------------------------------------------
    // Shared ArcSwap<Engine> & Binary `.dat` Snapshots (`BWB-1659`)
    // -----------------------------------------------------------------------

    /// Borrow the active `adblock::Engine` without locks (`ArcSwap::load`).
    #[inline]
    pub fn engine(&self) -> Guard<Arc<Engine>> {
        self.engine.load()
    }

    /// Return a clone of the shared `Arc<ArcSwap<Engine>>` handle for IO/worker threads.
    pub fn engine_arc(&self) -> Arc<ArcSwap<Engine>> {
        Arc::clone(&self.engine)
    }

    /// Atomically hot-swap the active `adblock::Engine` with zero lock contention or frame drops.
    pub fn swap_engine(&self, mut new_engine: Engine) {
        new_engine.use_resources(self.resources.clone());
        self.engine.store(Arc::new(new_engine));
    }

    /// Serialize the current active engine into a binary `.dat` snapshot byte vector.
    pub fn serialize_snapshot(&self) -> Vec<u8> {
        let engine = self.engine.load();
        serialize_engine_dat(&engine)
    }

    /// Atomically persist the active engine to `path` (`engine.dat`).
    pub fn save_snapshot(&self, path: &Path) -> Result<usize, ShieldError> {
        let engine = self.engine.load();
        save_engine_snapshot(path, &engine)
    }

    /// Deserialize a `.dat` snapshot from `path` and atomically hot-swap it into the Shield.
    pub fn load_and_swap_snapshot(&self, path: &Path) -> Result<(), ShieldError> {
        let engine = load_engine_snapshot(path, self.resources.clone())?;
        self.engine.store(Arc::new(engine));
        Ok(())
    }

    /// Replace the base filter list sources, recompile with `custom-filters.txt`, and hot-swap.
    pub fn update_base_sources_and_swap(
        &self,
        sources: Vec<FilterListSource>,
    ) -> Result<(), ShieldError> {
        {
            let mut guard = self.base_sources.write();
            *guard = sources
                .into_iter()
                .filter(|s| s.id != "custom-filters")
                .collect();
        }
        self.rebuild_and_swap()
    }

    /// Recompile the `Engine` from active base lists + `custom-filters.txt` + runtime allowlist
    /// and atomically swap it into `ArcSwap<Engine>`.
    pub fn rebuild_and_swap(&self) -> Result<(), ShieldError> {
        let mut all_sources = self.base_sources.read().clone();

        let custom_path = self
            .zapper
            .lock()
            .custom_filters_path()
            .map(Path::to_path_buf);
        if let Some(path) = custom_path
            && path.exists()
        {
            let text = std::fs::read_to_string(&path)?;
            all_sources.push(FilterListSource {
                id: "custom-filters".to_owned(),
                title: Some("Custom Filters".to_owned()),
                text,
            });
        }

        let new_engine = compile_engine(&all_sources, self.resources.clone(), self.debug_rules);
        self.engine.store(Arc::new(new_engine));
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Configuration, Per-Host Posture Overrides & Per-Site Host Allowlists
    // -----------------------------------------------------------------------

    pub fn config(&self) -> ShieldConfig {
        self.config.read().clone()
    }

    pub fn set_config(&self, config: ShieldConfig) {
        self.default_mode_atomic
            .store(mode_to_u8(config.mode), Ordering::Release);
        *self.config.write() = config;
    }

    /// Set a per-host Shield posture override (`Off | Standard | Strict`).
    pub fn set_host_mode(&self, host: &str, mode: ShieldMode) {
        let normalized = normalize_host(host);
        if normalized.is_empty() {
            return;
        }
        let mut overrides = self.host_overrides.write();
        overrides.insert(normalized, mode);
        self.has_host_overrides.store(true, Ordering::Release);
    }

    /// Remove a per-host posture override so the host inherits global `config.mode`.
    pub fn clear_host_mode(&self, host: &str) {
        let normalized = normalize_host(host);
        let mut overrides = self.host_overrides.write();
        overrides.remove(&normalized);
        self.has_host_overrides
            .store(!overrides.is_empty(), Ordering::Release);
    }

    /// Inspect an explicit per-host posture override, if set.
    pub fn host_mode_override(&self, host: &str) -> Option<ShieldMode> {
        if !self.has_host_overrides.load(Ordering::Acquire) {
            return None;
        }
        let normalized = normalize_host(host);
        self.host_overrides.read().get(&normalized).copied()
    }

    /// Compute the effective [`ShieldMode`] for `host` (per-host override takes precedence).
    pub fn effective_mode_for_host(&self, host: &str) -> ShieldMode {
        if self.has_host_overrides.load(Ordering::Acquire) {
            let normalized = normalize_host(host);
            if let Some(&mode) = self.host_overrides.read().get(&normalized) {
                return mode;
            }
        }
        u8_to_mode(self.default_mode_atomic.load(Ordering::Acquire))
    }

    /// Allow `blocked_host` when loaded on first-party `on_site` (`omasium shield allow`).
    pub fn allow_host_on(&self, blocked_host: &str, on_site: &str) {
        let blocked = normalize_host(blocked_host);
        let site = normalize_host(on_site);
        if blocked.is_empty() || site.is_empty() {
            return;
        }
        let mut map = self.host_allowlist.write();
        map.entry(site).or_default().insert(blocked);
        self.has_host_allowlist.store(true, Ordering::Release);
    }

    /// Returns `true` if `request_host` is explicitly allowlisted on first-party `source_host`.
    pub fn is_host_allowed_on(&self, request_host: &str, source_host: &str) -> bool {
        if !self.has_host_allowlist.load(Ordering::Acquire) {
            return false;
        }
        let req = normalize_host(request_host);
        let site = normalize_host(source_host);
        self.host_allowlist
            .read()
            .get(&site)
            .is_some_and(|set| set.contains(&req))
    }

    /// Return metadata descriptors for the configured filter lists.
    pub fn list_metadata(&self) -> Vec<FilterListMetadata> {
        let cfg = self.config.read();
        default_list_metadata(&cfg.lists, cfg.cookie_banners)
    }

    // -----------------------------------------------------------------------
    // Layer 1: URL Hygiene & Debounce (`OnBeforeBrowse` / `Copy Address`)
    // -----------------------------------------------------------------------

    /// Apply Layer 1 URL hygiene (bounce debounce, tracking param strip, `$removeparam`,
    /// HTTPS-First upgrade) respecting `ShieldConfig` and per-host `ShieldMode::Off`.
    pub fn clean_navigation_url(&self, raw_url: &str) -> UrlHygieneResult {
        let host = extract_url_host(raw_url);
        if !host.is_empty() && !self.effective_mode_for_host(&host).is_enabled() {
            return UrlHygieneResult {
                url: raw_url.to_owned(),
                changed: false,
                stripped_params: Vec::new(),
                debounced_from: None,
                upgraded_to_https: false,
            };
        }

        let cfg = self.config.read();
        let hygiene_cfg = UrlHygieneConfig {
            strip_params: cfg.strip_params,
            debounce: cfg.debounce,
            https_upgrade: cfg.https_upgrade,
        };
        drop(cfg);

        let mut res = clean_url(raw_url, hygiene_cfg);

        // If debouncing landed on a host whose Shield mode is explicitly Off, still honor
        // $removeparam only when the final destination host has Shield enabled.
        let final_host = extract_url_host(&res.url);
        if hygiene_cfg.strip_params
            && (final_host.is_empty() || self.effective_mode_for_host(&final_host).is_enabled())
            && let Ok(req) = Request::new(&res.url, &res.url, "document", "get")
        {
            let engine = self.engine.load();
            let check = engine.check_network_request(&req);
            if let Some(rewritten) = check.rewritten_url
                && rewritten != res.url
            {
                res.url = rewritten;
                res.changed = res.url != raw_url;
            }
        }

        res
    }

    /// Clean a URL for `Copy Address` (strips tracking params and unwraps bounce trackers
    /// without altering `http://` scheme if the user explicitly copied an HTTP link).
    pub fn clean_copy_url(&self, raw_url: &str) -> UrlHygieneResult {
        let cfg = self.config.read();
        let hygiene_cfg = UrlHygieneConfig {
            strip_params: cfg.strip_params,
            debounce: cfg.debounce,
            https_upgrade: false,
        };
        drop(cfg);
        clean_url(raw_url, hygiene_cfg)
    }

    // -----------------------------------------------------------------------
    // Layer 2: Lock-Free Network Blocking, `$redirect` Surrogates & `$csp`
    // -----------------------------------------------------------------------

    /// Lock-free hot-path network request check (`< 0.15 ms` p99 target, `BWB-1660`).
    ///
    /// Returns `Allow | Cancel | RedirectSurrogate { mime, body } | InjectCsp(String)`.
    #[inline]
    pub fn check_network_request(
        &self,
        url: &str,
        source_url: &str,
        resource_type: &str,
    ) -> NetworkDecision {
        self.check_network_request_with_method(url, source_url, resource_type, "get")
    }

    /// Lock-free hot-path network request check with explicit HTTP method.
    #[inline]
    pub fn check_network_request_with_method(
        &self,
        url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
    ) -> NetworkDecision {
        self.evaluate_network_request(None, url, source_url, resource_type, method)
            .decision
    }

    /// Full Layer 2 evaluation returning decision, matched rule, `$removeparam` rewrite,
    /// and optionally recording blocked/redirected/CSP events into `tab_id`'s live log.
    pub fn evaluate_network_request(
        &self,
        tab_id: Option<&str>,
        url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
    ) -> NetworkEvaluation {
        // Fast lock-free posture check.
        let default_mode = u8_to_mode(self.default_mode_atomic.load(Ordering::Acquire));
        let has_overrides = self.has_host_overrides.load(Ordering::Acquire);
        let has_allowlist = self.has_host_allowlist.load(Ordering::Acquire);

        if !has_overrides && !default_mode.is_enabled() {
            return NetworkEvaluation::allow();
        }

        if has_overrides {
            let site_host = extract_url_host(source_url);
            if !site_host.is_empty() && !self.effective_mode_for_host(&site_host).is_enabled() {
                return NetworkEvaluation::allow();
            }
        }

        if has_allowlist {
            let req_host = extract_url_host(url);
            let site_host = extract_url_host(source_url);
            if !req_host.is_empty()
                && !site_host.is_empty()
                && self.is_host_allowed_on(&req_host, &site_host)
            {
                return NetworkEvaluation::allow();
            }
        }

        let Ok(request) = Request::new(url, source_url, resource_type, method) else {
            return NetworkEvaluation::allow();
        };

        let engine = self.engine.load();
        let result = engine.check_network_request(&request);
        let matched_rule = result
            .filter
            .as_ref()
            .and_then(|info| info.raw_line.clone());

        if result.should_block() {
            if let Some(redirect_data_url) = result.redirect.as_deref()
                && let Some((mime, body)) = decode_redirect_data_url(redirect_data_url)
            {
                if let Some(tid) = tab_id {
                    self.record_block(
                        tid,
                        BlockedEntry {
                            host: request.hostname.clone(),
                            url: url.to_owned(),
                            resource_type: resource_type.to_owned(),
                            matched_rule: matched_rule.clone(),
                            layer: ShieldLayer::RedirectSurrogate,
                            timestamp_ms: now_unix_ms(),
                            cname_target: None,
                        },
                    );
                }
                return NetworkEvaluation {
                    decision: NetworkDecision::RedirectSurrogate { mime, body },
                    matched_rule,
                    rewritten_url: None,
                    layer: Some(ShieldLayer::RedirectSurrogate),
                    cname_target: None,
                };
            }

            if let Some(tid) = tab_id {
                self.record_block(
                    tid,
                    BlockedEntry {
                        host: request.hostname.clone(),
                        url: url.to_owned(),
                        resource_type: resource_type.to_owned(),
                        matched_rule: matched_rule.clone(),
                        layer: ShieldLayer::NetworkBlock,
                        timestamp_ms: now_unix_ms(),
                        cname_target: None,
                    },
                );
            }
            return NetworkEvaluation {
                decision: NetworkDecision::Cancel,
                matched_rule,
                rewritten_url: None,
                layer: Some(ShieldLayer::NetworkBlock),
                cname_target: None,
            };
        }

        // Document / subdocument `$csp` injection check.
        if matches!(
            request.request_type,
            RequestType::Document | RequestType::Subdocument
        ) && let Some(csp) = engine.get_csp_directives(&request)
        {
            if let Some(tid) = tab_id {
                self.record_block(
                    tid,
                    BlockedEntry {
                        host: request.hostname.clone(),
                        url: url.to_owned(),
                        resource_type: resource_type.to_owned(),
                        matched_rule: Some(format!("$csp={csp}")),
                        layer: ShieldLayer::CspInject,
                        timestamp_ms: now_unix_ms(),
                        cname_target: None,
                    },
                );
            }
            return NetworkEvaluation {
                decision: NetworkDecision::InjectCsp(csp),
                matched_rule: None,
                rewritten_url: result.rewritten_url,
                layer: Some(ShieldLayer::CspInject),
                cname_target: None,
            };
        }

        NetworkEvaluation {
            decision: NetworkDecision::Allow,
            matched_rule: None,
            rewritten_url: result.rewritten_url,
            layer: None,
            cname_target: None,
        }
    }

    // -----------------------------------------------------------------------
    // Layer 3: Bounded Async CNAME Uncloaking
    // -----------------------------------------------------------------------

    /// Install or replace the Layer 3 [`CnameUncloaker`].
    pub fn set_cname_uncloaker(&self, uncloaker: Option<Arc<CnameUncloaker>>) {
        *self.cname_uncloaker.write() = uncloaker;
    }

    /// Evaluate a network request through Layer 2 and (if allowed) Layer 3 CNAME uncloaking
    /// using synchronous cache + resolver lookup.
    pub fn evaluate_network_request_with_cname(
        &self,
        tab_id: Option<&str>,
        url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
    ) -> NetworkEvaluation {
        let eval = self.evaluate_network_request(tab_id, url, source_url, resource_type, method);
        if eval.decision.is_blocked_or_redirected() {
            return eval;
        }

        let site_host = extract_url_host(source_url);
        if !site_host.is_empty() && !self.effective_mode_for_host(&site_host).is_enabled() {
            return eval;
        }
        if !self.config.read().cname_uncloak {
            return eval;
        }

        let Some(uncloaker) = self.cname_uncloaker.read().clone() else {
            return eval;
        };

        let req_host = extract_url_host(url);
        if req_host.is_empty() || !is_cname_uncloak_candidate(&req_host) {
            return eval;
        }

        let Ok(Some(canonical_host)) = uncloaker.resolve_sync(&req_host) else {
            return eval;
        };

        self.apply_cname_canonical_check(
            tab_id,
            url,
            source_url,
            resource_type,
            method,
            &canonical_host,
            eval,
        )
    }

    /// Non-blocking Layer 2 + Layer 3 evaluation for the CEF IO thread: checks the bounded
    /// CNAME cache immediately and schedules a background lookup on cache misses.
    pub fn evaluate_network_request_with_cached_cname(
        &self,
        tab_id: Option<&str>,
        url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
    ) -> NetworkEvaluation {
        let eval = self.evaluate_network_request(tab_id, url, source_url, resource_type, method);
        if eval.decision.is_blocked_or_redirected() {
            return eval;
        }

        let site_host = extract_url_host(source_url);
        if !site_host.is_empty() && !self.effective_mode_for_host(&site_host).is_enabled() {
            return eval;
        }
        if !self.config.read().cname_uncloak {
            return eval;
        }

        let Some(uncloaker) = self.cname_uncloaker.read().clone() else {
            return eval;
        };

        let req_host = extract_url_host(url);
        if req_host.is_empty() {
            return eval;
        }

        match uncloaker.lookup_cached_or_prefetch(&req_host) {
            CnameLookupState::Hit(Some(canonical_host)) => self.apply_cname_canonical_check(
                tab_id,
                url,
                source_url,
                resource_type,
                method,
                &canonical_host,
                eval,
            ),
            CnameLookupState::Hit(None) | CnameLookupState::Pending | CnameLookupState::Skipped => {
                eval
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_cname_canonical_check(
        &self,
        tab_id: Option<&str>,
        url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
        canonical_host: &str,
        fallback: NetworkEvaluation,
    ) -> NetworkEvaluation {
        let engine = self.engine.load();
        if let Some(matched) = CnameUncloaker::evaluate_canonical_target(
            &engine,
            url,
            source_url,
            resource_type,
            method,
            canonical_host,
        ) {
            if let Some(tid) = tab_id {
                self.record_block(
                    tid,
                    BlockedEntry {
                        host: matched.original_host.clone(),
                        url: url.to_owned(),
                        resource_type: resource_type.to_owned(),
                        matched_rule: matched.matched_rule.clone(),
                        layer: ShieldLayer::CnameUncloak,
                        timestamp_ms: now_unix_ms(),
                        cname_target: Some(matched.canonical_host.clone()),
                    },
                );
            }
            NetworkEvaluation {
                decision: NetworkDecision::Cancel,
                matched_rule: matched.matched_rule,
                rewritten_url: None,
                layer: Some(ShieldLayer::CnameUncloak),
                cname_target: Some(matched.canonical_host),
            }
        } else {
            fallback
        }
    }

    // -----------------------------------------------------------------------
    // Layer 4: Pre-Parse Scriptlets, YouTube InnerTube Pruning & SponsorBlock
    // -----------------------------------------------------------------------

    /// Generate pre-parse scriptlet JS for `CefRenderProcessHandler::OnContextCreated`.
    /// Returns an empty bundle when Shield is `Off` on the URL's host.
    pub fn pre_parse_scriptlets(&self, url: &str) -> PreParseScriptletBundle {
        let host = extract_url_host(url);
        if !host.is_empty() && !self.effective_mode_for_host(&host).is_enabled() {
            return PreParseScriptletBundle::empty();
        }
        let engine = self.engine.load();
        scriptlets_for_url(&engine, url)
    }

    /// Prune YouTube `/youtubei/v1/player` JSON ad keys unless Shield is `Off` on that host.
    pub fn prune_youtube_player_json_for_url(
        &self,
        url: &str,
        raw_json: &str,
    ) -> Result<(String, YoutubePruneStats), ShieldError> {
        let host = extract_url_host(url);
        if !host.is_empty() && !self.effective_mode_for_host(&host).is_enabled() {
            return Ok((raw_json.to_owned(), YoutubePruneStats::default()));
        }
        if !is_youtube_player_endpoint(url) {
            return Ok((raw_json.to_owned(), YoutubePruneStats::default()));
        }
        prune_youtube_player_json(raw_json)
    }

    /// Build a privacy-preserving 4-char SHA-256 prefix SponsorBlock query ONLY when
    /// opt-in `shield.sponsorblock` is enabled in [`ShieldConfig`].
    pub fn build_sponsorblock_query_if_enabled(
        &self,
        video_id: &str,
        categories: &[SponsorCategory],
    ) -> Result<Option<SponsorBlockQuery>, ShieldError> {
        if !self.config.read().sponsorblock {
            return Ok(None);
        }
        build_sponsorblock_query(video_id, categories).map(Some)
    }

    // -----------------------------------------------------------------------
    // Layer 5: Cosmetics, Incremental Class/ID Hiding & Element Zapper
    // -----------------------------------------------------------------------

    /// Compute zero-flash `document_start` cosmetic hiding resources for `url`.
    /// Returns an empty bundle when Shield is `Off` on `url`'s host.
    pub fn cosmetic_resources(&self, url: &str) -> CosmeticBundle {
        let host = extract_url_host(url);
        if !host.is_empty() && !self.effective_mode_for_host(&host).is_enabled() {
            return CosmeticBundle::empty();
        }
        let engine = self.engine.load();
        cosmetic_resources_for_url(&engine, url)
    }

    /// Compute incremental generic CSS hiding selectors for newly observed DOM classes/IDs.
    pub fn hidden_class_id_selectors(
        &self,
        url: &str,
        classes: impl IntoIterator<Item = impl AsRef<str>>,
        ids: impl IntoIterator<Item = impl AsRef<str>>,
        exceptions: &HashSet<String>,
    ) -> IncrementalCosmeticUpdate {
        let host = extract_url_host(url);
        if !host.is_empty() && !self.effective_mode_for_host(&host).is_enabled() {
            return IncrementalCosmeticUpdate::default();
        }
        let engine = self.engine.load();
        incremental_hidden_selectors(&engine, classes, ids, exceptions)
    }

    /// Return the configured `custom-filters.txt` path (for `omasium shield custom path`).
    pub fn custom_filters_path(&self) -> Option<PathBuf> {
        self.zapper
            .lock()
            .custom_filters_path()
            .map(Path::to_path_buf)
    }

    /// 1-click Element Zapper: appends `host##selector` cleanly to `custom-filters.txt`
    /// and atomically hot-rebuilds + swaps the active `adblock::Engine`.
    pub fn zap_selector(&self, host: &str, selector: &str) -> Result<ZapEntry, ShieldError> {
        let entry = self.zapper.lock().zap_selector(host, selector)?;
        self.rebuild_and_swap()?;
        Ok(entry)
    }

    /// Undo the most recent Element Zapper rule, updating `custom-filters.txt` and hot-swapping.
    pub fn undo_last_zap(&self) -> Result<Option<ZapEntry>, ShieldError> {
        let undone = self.zapper.lock().undo_last_zap()?;
        if undone.is_some() {
            self.rebuild_and_swap()?;
        }
        Ok(undone)
    }

    // -----------------------------------------------------------------------
    // Layer 6: Pragmatic Anti-Fingerprinting Policy
    // -----------------------------------------------------------------------

    /// Compute the effective Layer 6 anti-fingerprinting policy for `host` and privacy mode.
    pub fn anti_fingerprint_policy(
        &self,
        host: &str,
        is_private: bool,
        session_seed: Option<[u8; 32]>,
    ) -> AntiFingerprintPolicy {
        let mode = self.effective_mode_for_host(host);
        AntiFingerprintPolicy::for_mode(mode, is_private, session_seed)
    }

    // -----------------------------------------------------------------------
    // Per-Tab Live Blocked Log & Quiet UX Helpers (`docs/shield.md` §3)
    // -----------------------------------------------------------------------

    /// Append a blocked/redirected/CSP event to `tab_id`'s bounded ring buffer.
    pub fn record_block(&self, tab_id: &str, entry: BlockedEntry) {
        let mut logs = self.tab_logs.write();
        let tab_log = logs.entry(tab_id.to_owned()).or_default();
        tab_log.total_count = tab_log.total_count.saturating_add(1);
        if tab_log.entries.len() >= MAX_TAB_LOG_ENTRIES {
            tab_log.entries.pop_front();
        }
        tab_log.entries.push_back(entry);
    }

    /// Inspect live Shield status for `tab_id` and its committed `current_host`.
    pub fn tab_status(&self, tab_id: &str, current_host: &str) -> TabShieldStatus {
        let host = normalize_host(current_host);
        let mode = self.effective_mode_for_host(&host);
        let logs = self.tab_logs.read();
        let (blocked_count, recent_blocks) = logs
            .get(tab_id)
            .map(|l| (l.total_count, l.entries.iter().cloned().collect()))
            .unwrap_or_else(|| (0, Vec::new()));

        TabShieldStatus {
            tab_id: tab_id.to_owned(),
            host,
            mode,
            blocked_count,
            recent_blocks,
            show_lowered_indicator: mode == ShieldMode::Off,
        }
    }

    /// Return all buffered blocked entries for `tab_id` in chronological order.
    pub fn tab_blocked_log(&self, tab_id: &str) -> Vec<BlockedEntry> {
        self.tab_logs
            .read()
            .get(tab_id)
            .map(|l| l.entries.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Clear a tab's blocked-request log (e.g., on top-level navigation commit).
    pub fn clear_tab_log(&self, tab_id: &str) {
        self.tab_logs.write().remove(tab_id);
    }

    /// Format a tab's blocked log as concise Markdown for `Copy log to Agent` (`docs/shield.md` §3).
    pub fn format_tab_log_for_agent(&self, tab_id: &str, current_host: &str) -> String {
        let status = self.tab_status(tab_id, current_host);
        let mut out = format!(
            "Shield log for {} (tab {}, mode={}, total_blocked={}):\n",
            status.host, status.tab_id, status.mode, status.blocked_count
        );
        for entry in &status.recent_blocks {
            let rule = entry.matched_rule.as_deref().unwrap_or("<unnamed rule>");
            if let Some(cname) = &entry.cname_target {
                let _ = writeln!(
                    out,
                    "- [{}] {} (CNAME -> {}) ({}) rule={} url={}",
                    entry.layer, entry.host, cname, entry.resource_type, rule, entry.url
                );
            } else {
                let _ = writeln!(
                    out,
                    "- [{}] {} ({}) rule={} url={}",
                    entry.layer, entry.host, entry.resource_type, rule, entry.url
                );
            }
        }
        out
    }
}

fn extract_url_host(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw)
        && let Some(host) = parsed.host_str()
    {
        return normalize_host(host);
    }
    normalize_host(raw)
}

const fn mode_to_u8(mode: ShieldMode) -> u8 {
    match mode {
        ShieldMode::Off => 0,
        ShieldMode::Standard => 1,
        ShieldMode::Strict => 2,
    }
}

const fn u8_to_mode(val: u8) -> ShieldMode {
    match val {
        0 => ShieldMode::Off,
        2 => ShieldMode::Strict,
        _ => ShieldMode::Standard,
    }
}
