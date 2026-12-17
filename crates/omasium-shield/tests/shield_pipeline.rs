//! Comprehensive unit, integration, privacy-invariant, and performance-gate tests
//! for `omasium-shield` (`BWB-1658`, `BWB-1659`, `BWB-1660`, `BWB-1661`, `BWB-1664`, `BWB-1665`).

use std::collections::{HashMap, HashSet};
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use omasium_shield::{
    AntiFingerprintPolicy, CnameCache, CnameCacheConfig, CnameError, CnameLookupState, CnameRecord,
    CnameResolver, CnameUncloaker, CookieStoragePolicy, FarblingLevel, FilterListSource,
    FilterListUpdateOutcome, FilterListUpdateResponse, NetworkDecision,
    SPONSORBLOCK_HASH_PREFIX_LEN, ScriptletCall, Shield, ShieldConfig, ShieldError, ShieldLayer,
    ShieldMode, SponsorCategory, SystemUdpCnameResolver, TRANSPARENT_1X1_GIF, UrlHygieneConfig,
    WebRtcIpPolicy, build_pre_parse_payload, build_sponsorblock_query, build_update_request,
    clean_url, compile_engine, compute_sha256_hex, debounce_redirect_url,
    derive_domain_farbling_token, derive_farbling_noise_unit, deserialize_engine_dat,
    detect_procedural_selector, encode_cname_query, format_allow_host_rule,
    is_cname_uncloak_candidate, is_https_upgrade_exempt, is_standard_chrome_linux_ua,
    is_youtube_player_endpoint, load_filter_sources, parse_cname_response,
    parse_resolv_conf_nameservers, parse_sponsorblock_response, procedural_evaluator_script,
    prune_youtube_player_json, segment_at_time, serialize_engine_dat, sponsorblock_hash_prefix,
    strip_tracking_params, upgrade_https, validate_filter_list_update, verify_sha256_hex,
};
use tempfile::TempDir;

// ===========================================================================
// Layer 1: URL Hygiene, Bounce-Tracker Debounce & HTTPS-First Upgrade
// ===========================================================================

#[test]
fn layer1_strips_tracking_params_and_preserves_legitimate_params() {
    let dirty = "https://news.example.com/article/42?utm_source=newsletter&utm_medium=email&utm_campaign=launch&fbclid=IwAR123&gclid=CjwK&msclkid=ms99&mc_cid=abc&mc_eid=def&igshid=ig1&page=3&sort=recent#comments";
    let (cleaned, removed) = strip_tracking_params(dirty);
    assert_eq!(
        cleaned,
        "https://news.example.com/article/42?page=3&sort=recent#comments"
    );
    assert_eq!(removed.len(), 9);

    // Dropping all query params leaves no trailing `?`
    let only_trackers = "https://example.org/docs?utm_source=x&fbclid=999";
    let (cleaned_no_query, removed2) = strip_tracking_params(only_trackers);
    assert_eq!(cleaned_no_query, "https://example.org/docs");
    assert_eq!(removed2, vec!["utm_source", "fbclid"]);

    // Host-scoped `si` stripped on YouTube/Spotify, preserved on generic sites
    let (yt_clean, _) = strip_tracking_params("https://youtu.be/dQw4w9WgXcQ?si=track123&t=42");
    assert_eq!(yt_clean, "https://youtu.be/dQw4w9WgXcQ?t=42");

    let (app_clean, app_removed) =
        strip_tracking_params("https://app.example.com/oauth?si=keepme&state=xyz");
    assert_eq!(
        app_clean,
        "https://app.example.com/oauth?si=keepme&state=xyz"
    );
    assert!(app_removed.is_empty());
}

#[test]
fn layer1_debounces_known_bounce_trackers_and_rejects_unsafe_targets() {
    let fb =
        "https://l.facebook.com/l.php?u=https%3A%2F%2Fdocs.rs%2Fadblock%3Futm_source%3Dfb&h=AT1";
    let res = clean_url(fb, UrlHygieneConfig::default());
    assert_eq!(res.debounced_from.as_deref(), Some("l.facebook.com"));
    assert_eq!(res.url, "https://docs.rs/adblock");
    assert_eq!(res.stripped_params, vec!["utm_source"]);

    let reddit = "https://out.reddit.com/t3_abc?url=http%3A%2F%2Fexample.com%2Fpost%3Ffbclid%3D123";
    let res = clean_url(reddit, UrlHygieneConfig::default());
    assert_eq!(res.debounced_from.as_deref(), Some("out.reddit.com"));
    assert_eq!(res.url, "https://example.com/post");
    assert!(res.upgraded_to_https);

    let safelink = "https://nam01.safelinks.protection.outlook.com/?url=https%3A%2F%2Fgithub.com%2Fbowerbird-si%2Fomasium&data=05";
    let (unwrapped, host) = debounce_redirect_url(safelink).expect("safelink unwrapped");
    assert_eq!(host, "nam01.safelinks.protection.outlook.com");
    assert_eq!(unwrapped, "https://github.com/bowerbird-si/omasium");

    // t.co unwrapped ONLY when target param is present
    let tco_with_target = "https://t.co/redirect?url=https%3A%2F%2Frust-lang.org%2F";
    let (tco_unwrapped, tco_host) = debounce_redirect_url(tco_with_target).expect("t.co target");
    assert_eq!(tco_host, "t.co");
    assert_eq!(tco_unwrapped, "https://rust-lang.org/");

    let tco_shortlink = "https://t.co/AbCdEf1234";
    assert!(debounce_redirect_url(tco_shortlink).is_none());

    // Security: NEVER unwrap to javascript:, data:, or file: schemes
    let evil = "https://l.facebook.com/l.php?u=javascript%3Aalert(1)";
    assert!(debounce_redirect_url(evil).is_none());

    let evil_file = "https://out.reddit.com/?url=file%3A%2F%2F%2Fetc%2Fpasswd";
    assert!(debounce_redirect_url(evil_file).is_none());
}

#[test]
fn layer1_https_first_exemptions_strictly_honored() {
    let exempt_urls = [
        "http://localhost:3000/api",
        "http://app.localhost:8080/",
        "http://127.0.0.1:8000/health",
        "http://127.0.1.1/",
        "http://[::1]:5173/",
        "http://10.0.0.5/admin",
        "http://172.16.0.1/status",
        "http://172.31.255.254/",
        "http://192.168.1.100:9090/",
        "http://169.254.169.254/latest",
        "http://100.64.0.12:8080/",
        "http://[fc00::1]/",
        "http://[fe80::1]/",
        "http://printer.local/ipp",
        "http://devbox.tail1a2b3.ts.net:8443/",
    ];
    for url in exempt_urls {
        assert!(
            upgrade_https(url).is_none(),
            "exempt local/LAN/Tailscale URL must NOT be upgraded: {url}"
        );
    }

    assert!(is_https_upgrade_exempt("localhost"));
    assert!(is_https_upgrade_exempt("127.0.0.1"));
    assert!(is_https_upgrade_exempt("::1"));
    assert!(is_https_upgrade_exempt("192.168.0.1"));
    assert!(is_https_upgrade_exempt("nas.local"));
    assert!(is_https_upgrade_exempt("server.tailnet.ts.net"));

    // Public hosts and public IPs MUST be upgraded
    assert_eq!(
        upgrade_https("http://example.com/hello?a=1").as_deref(),
        Some("https://example.com/hello?a=1")
    );
    assert_eq!(
        upgrade_https("http://example.com:80/hello").as_deref(),
        Some("https://example.com/hello")
    );
    assert_eq!(
        upgrade_https("http://93.184.216.34/").as_deref(),
        Some("https://93.184.216.34/")
    );
    assert_eq!(
        upgrade_https("http://172.15.0.1/").as_deref(),
        Some("https://172.15.0.1/")
    );
    assert_eq!(
        upgrade_https("http://172.32.0.1/").as_deref(),
        Some("https://172.32.0.1/")
    );
    assert_eq!(
        upgrade_https("http://notlocal.com/").as_deref(),
        Some("https://notlocal.com/")
    );
    assert_eq!(
        upgrade_https("http://fakets.net/").as_deref(),
        Some("https://fakets.net/")
    );
}

#[test]
fn layer1_clean_navigation_url_applies_removeparam_and_respects_host_off() {
    let shield = Shield::with_builtin_rules();

    let cleaned = shield.clean_navigation_url("https://shop.example/item?ref_tracker=xyz&id=42");
    assert_eq!(cleaned.url, "https://shop.example/item?id=42");
    assert!(cleaned.changed);

    // Copy URL strips trackers without forcing https upgrade on an http link
    let copied = shield.clean_copy_url("http://example.com/page?utm_source=copy&k=v");
    assert_eq!(copied.url, "http://example.com/page?k=v");
    assert!(!copied.upgraded_to_https);

    // Turning Shield Off on shop.example bypasses Layer 1 hygiene
    shield.set_host_mode("shop.example", ShieldMode::Off);
    let raw = "https://shop.example/item?utm_source=keep&ref_tracker=xyz";
    let bypassed = shield.clean_navigation_url(raw);
    assert_eq!(bypassed.url, raw);
    assert!(!bypassed.changed);
}

// ===========================================================================
// Layer 2: Network Blocking, `$redirect` Surrogates, `$csp` & Per-Host Off
// ===========================================================================

#[test]
fn layer2_blocks_ads_serves_all_surrogates_and_injects_csp() {
    let shield = Shield::with_builtin_rules();

    // Hard network cancel
    let cancel = shield.check_network_request(
        "https://doubleclick.net/ads/banner.js",
        "https://news.example.com/",
        "script",
    );
    assert_eq!(cancel, NetworkDecision::Cancel);

    // Compatibility unbreak (Stripe checkout allowed)
    let stripe = shield.check_network_request(
        "https://js.stripe.com/v3/",
        "https://shop.example.com/checkout",
        "script",
    );
    assert_eq!(stripe, NetworkDecision::Allow);

    // Surrogate 1: noopjs
    let noopjs = shield.check_network_request(
        "https://ads.example.com/sdk.js",
        "https://news.example.com/",
        "script",
    );
    match noopjs {
        NetworkDecision::RedirectSurrogate { mime, body } => {
            assert_eq!(mime, "application/javascript");
            assert!(String::from_utf8_lossy(&body).contains("use strict"));
        }
        other => panic!("expected noopjs surrogate, got {other:?}"),
    }

    // Surrogate 2: 1x1.gif
    let gif = shield.check_network_request(
        "https://ads.example.com/pixel.gif",
        "https://news.example.com/",
        "image",
    );
    match gif {
        NetworkDecision::RedirectSurrogate { mime, body } => {
            assert_eq!(mime, "image/gif");
            assert_eq!(body, TRANSPARENT_1X1_GIF);
            assert!(body.starts_with(b"GIF89a"));
        }
        other => panic!("expected 1x1.gif surrogate, got {other:?}"),
    }

    // Surrogate 3: noop-gtag (preserves checkout event_callback!)
    let gtag = shield.check_network_request(
        "https://www.googletagmanager.com/gtag/js?id=G-12345",
        "https://shop.example.com/checkout",
        "script",
    );
    match gtag {
        NetworkDecision::RedirectSurrogate { mime, body } => {
            assert_eq!(mime, "application/javascript");
            let js = String::from_utf8(body).expect("utf8 js");
            assert!(js.contains("window.gtag"));
            assert!(js.contains("event_callback"));
            assert!(js.contains("dataLayer"));
        }
        other => panic!("expected noop-gtag surrogate, got {other:?}"),
    }

    // Surrogate 4: nooptext
    let nooptext = shield.check_network_request(
        "https://youtube.com/api/stats/ads?v=123",
        "https://www.youtube.com/watch?v=123",
        "xmlhttprequest",
    );
    match nooptext {
        NetworkDecision::RedirectSurrogate { mime, body } => {
            assert_eq!(mime, "text/plain");
            assert!(body.is_empty());
        }
        other => panic!("expected nooptext surrogate, got {other:?}"),
    }

    // Surrogate 5: noopcss
    let noopcss = shield.check_network_request(
        "https://ads.example.com/styles.css",
        "https://news.example.com/",
        "stylesheet",
    );
    match noopcss {
        NetworkDecision::RedirectSurrogate { mime, body } => {
            assert_eq!(mime, "text/css");
            assert!(body.is_empty());
        }
        other => panic!("expected noopcss surrogate, got {other:?}"),
    }

    // $csp header injection on document request
    let csp = shield.check_network_request(
        "https://popunder-demo.example/index.html",
        "https://popunder-demo.example/index.html",
        "document",
    );
    assert_eq!(
        csp,
        NetworkDecision::InjectCsp("script-src 'self'".to_owned())
    );
}

#[test]
fn layer2_per_host_off_bypass_allowlist_and_tab_log() {
    let shield = Shield::with_builtin_rules();

    // Evaluate with tab logging enabled
    let eval = shield.evaluate_network_request(
        Some("t12"),
        "https://ads.example.net/loader.js",
        "https://bank.example.com/dashboard",
        "script",
        "get",
    );
    assert_eq!(eval.decision, NetworkDecision::Cancel);
    assert_eq!(eval.layer, Some(ShieldLayer::NetworkBlock));
    assert!(
        eval.matched_rule
            .as_deref()
            .unwrap_or("")
            .contains("ads.example.net")
    );

    let status = shield.tab_status("t12", "bank.example.com");
    assert_eq!(status.mode, ShieldMode::Standard);
    assert_eq!(status.blocked_count, 1);
    assert!(!status.show_lowered_indicator);
    assert_eq!(status.recent_blocks.len(), 1);
    assert_eq!(status.recent_blocks[0].host, "ads.example.net");

    let agent_log = shield.format_tab_log_for_agent("t12", "bank.example.com");
    assert!(agent_log.contains("bank.example.com"));
    assert!(agent_log.contains("ads.example.net"));

    // Per-host allowlist (`omasium shield allow --host ads.example.net --on bank.example.com`)
    shield.allow_host_on("ads.example.net", "bank.example.com");
    assert_eq!(
        shield.check_network_request(
            "https://ads.example.net/loader.js",
            "https://bank.example.com/dashboard",
            "script",
        ),
        NetworkDecision::Allow
    );
    // Still blocked on other sites
    assert_eq!(
        shield.check_network_request(
            "https://ads.example.net/loader.js",
            "https://other.example.com/",
            "script",
        ),
        NetworkDecision::Cancel
    );

    // Per-host ShieldMode::Off bypasses all blocking, surrogates, and $csp
    shield.set_host_mode("bank.example.com", ShieldMode::Off);
    assert_eq!(
        shield.check_network_request(
            "https://doubleclick.net/ads.js",
            "https://bank.example.com/dashboard",
            "script",
        ),
        NetworkDecision::Allow
    );
    let lowered_status = shield.tab_status("t12", "bank.example.com");
    assert_eq!(lowered_status.mode, ShieldMode::Off);
    assert!(lowered_status.show_lowered_indicator);
}

// ===========================================================================
// Layer 3: Bounded Async CNAME Uncloaking Cache & Mock/UDP DNS Resolver
// ===========================================================================

struct MockCnameResolver {
    records: HashMap<String, Option<CnameRecord>>,
    calls: AtomicUsize,
}

impl MockCnameResolver {
    fn new(records: HashMap<String, Option<CnameRecord>>) -> Self {
        Self {
            records,
            calls: AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl CnameResolver for MockCnameResolver {
    fn resolve_cname(&self, hostname: &str) -> Result<Option<CnameRecord>, CnameError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.records.get(hostname).cloned().flatten())
    }
}

#[test]
fn layer3_cname_candidate_filtering_cache_lru_ttl_and_uncloaking() {
    // Only 3rd-level+ non-local subdomains are probed
    assert!(is_cname_uncloak_candidate("metrics.site.com"));
    assert!(is_cname_uncloak_candidate("a.b.site.co.uk"));
    assert!(!is_cname_uncloak_candidate("site.com"));
    assert!(!is_cname_uncloak_candidate("example.co.uk")); // 3-label PSL apex!
    assert!(!is_cname_uncloak_candidate("localhost"));
    assert!(!is_cname_uncloak_candidate("sub.localhost"));
    assert!(!is_cname_uncloak_candidate("127.0.0.1"));
    assert!(!is_cname_uncloak_candidate("::1"));
    assert!(!is_cname_uncloak_candidate("a.printer.local"));
    assert!(!is_cname_uncloak_candidate("a.box.ts.net"));

    // Bounded LRU + TTL cache test with synthetic time (zero sleeps)
    let cache = CnameCache::new(CnameCacheConfig {
        max_entries: 2,
        min_ttl: Duration::from_secs(10),
        max_ttl: Duration::from_secs(600),
        negative_ttl: Duration::from_secs(60),
    });
    let t0 = Instant::now();
    cache.insert_at(
        "a.site.com",
        Some(CnameRecord {
            canonical_name: "tracker-a.net".to_owned(),
            ttl: Duration::from_secs(30),
        }),
        t0,
    );
    cache.insert_at(
        "b.site.com",
        Some(CnameRecord {
            canonical_name: "tracker-b.net".to_owned(),
            ttl: Duration::from_secs(30),
        }),
        t0,
    );
    // Touch a.site.com so b.site.com becomes LRU
    assert_eq!(
        cache.get_at("a.site.com", t0 + Duration::from_secs(1)),
        Some(Some("tracker-a.net".to_owned()))
    );
    // Insert negative entry for c.site.com -> evicts b.site.com
    cache.insert_at("c.site.com", None, t0 + Duration::from_secs(2));
    assert_eq!(cache.len(), 2);
    assert_eq!(
        cache.get_at("b.site.com", t0 + Duration::from_secs(3)),
        None
    );
    assert_eq!(
        cache.get_at("c.site.com", t0 + Duration::from_secs(3)),
        Some(None)
    );
    // TTL expiration after 31s evicts a.site.com
    assert_eq!(
        cache.get_at("a.site.com", t0 + Duration::from_secs(31)),
        None
    );

    // End-to-end Shield CNAME uncloaking via MockCnameResolver
    let mut records = HashMap::new();
    records.insert(
        "metrics.site.com".to_owned(),
        Some(CnameRecord {
            canonical_name: "collect.vendor-tracker.net".to_owned(),
            ttl: Duration::from_secs(120),
        }),
    );
    records.insert(
        "cdn.site.com".to_owned(),
        Some(CnameRecord {
            canonical_name: "d1234.cloudfront.net".to_owned(),
            ttl: Duration::from_secs(120),
        }),
    );
    let resolver = Arc::new(MockCnameResolver::new(records));
    let uncloaker = Arc::new(CnameUncloaker::new(
        Arc::clone(&resolver) as Arc<dyn CnameResolver>,
        CnameCacheConfig::default(),
    ));

    let shield = Shield::with_builtin_rules();
    shield.set_cname_uncloaker(Some(Arc::clone(&uncloaker)));

    // 1. First-party disguised tracker `metrics.site.com` -> `collect.vendor-tracker.net` BLOCKED!
    let eval = shield.evaluate_network_request_with_cname(
        Some("t7"),
        "https://metrics.site.com/v1/event",
        "https://site.com/",
        "xmlhttprequest",
        "post",
    );
    assert_eq!(eval.decision, NetworkDecision::Cancel);
    assert_eq!(eval.layer, Some(ShieldLayer::CnameUncloak));
    assert_eq!(
        eval.cname_target.as_deref(),
        Some("collect.vendor-tracker.net")
    );
    assert_eq!(resolver.call_count(), 1);

    // Second request hits bounded CNAME cache without calling resolver again
    let eval2 = shield.evaluate_network_request_with_cname(
        Some("t7"),
        "https://metrics.site.com/v1/pageview",
        "https://site.com/",
        "xmlhttprequest",
        "post",
    );
    assert_eq!(eval2.decision, NetworkDecision::Cancel);
    assert_eq!(resolver.call_count(), 1);

    // 2. Apex domain `site.com` is NOT probed via DNS
    let apex = shield.evaluate_network_request_with_cname(
        Some("t7"),
        "https://site.com/api/data",
        "https://site.com/",
        "xmlhttprequest",
        "get",
    );
    assert_eq!(apex.decision, NetworkDecision::Allow);
    assert_eq!(resolver.call_count(), 1);

    // 3. Benign CNAME (`cdn.site.com` -> `d1234.cloudfront.net`) allowed
    let benign = shield.evaluate_network_request_with_cname(
        Some("t7"),
        "https://cdn.site.com/app.js",
        "https://site.com/",
        "script",
        "get",
    );
    assert_eq!(benign.decision, NetworkDecision::Allow);
    assert_eq!(resolver.call_count(), 2);

    // 4. Async cached-or-prefetch path populates cache on background thread
    uncloaker.cache().clear();
    assert_eq!(
        uncloaker.lookup_cached_or_prefetch("metrics.site.com"),
        CnameLookupState::Pending
    );
    // Wait briefly for the mock background thread to finish inserting into cache
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let CnameLookupState::Hit(Some(target)) =
            uncloaker.lookup_cached_or_prefetch("metrics.site.com")
        {
            assert_eq!(target, "collect.vendor-tracker.net");
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let cached_eval = shield.evaluate_network_request_with_cached_cname(
        Some("t7"),
        "https://metrics.site.com/v1/hit",
        "https://site.com/",
        "xmlhttprequest",
        "post",
    );
    assert_eq!(cached_eval.decision, NetworkDecision::Cancel);
    assert_eq!(cached_eval.layer, Some(ShieldLayer::CnameUncloak));
}

#[test]
fn layer3_real_udp_rfc1035_cname_resolver_loopback() {
    let servers = parse_resolv_conf_nameservers(
        "# comment\nsearch lan\nnameserver 127.0.0.53\nnameserver 1.1.1.1 # cloudflare\n",
    );
    assert_eq!(servers.len(), 2);
    assert_eq!(servers[0].to_string(), "127.0.0.53:53");
    assert_eq!(servers[1].to_string(), "1.1.1.1:53");

    // Spin up a deterministic local loopback UDP DNS responder returning a CNAME chain
    // with RFC 1035 compression pointers: metrics.site.com -> vendor-tracker.net.
    let server = UdpSocket::bind("127.0.0.1:0").expect("bind loopback udp");
    let addr = server.local_addr().expect("local addr");
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set timeout");

    let handle = std::thread::spawn(move || {
        let mut req = [0u8; 512];
        let (len, peer) = server.recv_from(&mut req).expect("recv dns query");
        assert!(len >= 12);
        let txid = [req[0], req[1]];

        // Build DNS response mirroring the question at offset 12, then 1 CNAME answer
        // whose owner uses compression pointer 0xC00C pointing to offset 12!
        let mut resp = Vec::new();
        resp.extend_from_slice(&txid);
        resp.extend_from_slice(&0x8180u16.to_be_bytes()); // QR=1, RD=1, RA=1, NOERROR
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        resp.extend_from_slice(&1u16.to_be_bytes()); // ANCOUNT=1
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());
        // Copy exact question section from query
        resp.extend_from_slice(&req[12..len]);

        // Answer RR: pointer to question name (0xC0, 0x0C), TYPE=CNAME (5), CLASS=IN (1), TTL=180
        resp.extend_from_slice(&[0xc0, 0x0c]);
        resp.extend_from_slice(&5u16.to_be_bytes());
        resp.extend_from_slice(&1u16.to_be_bytes());
        resp.extend_from_slice(&180u32.to_be_bytes());
        let rdata: &[u8] = &[
            14, b'v', b'e', b'n', b'd', b'o', b'r', b'-', b't', b'r', b'a', b'c', b'k', b'e', b'r',
            3, b'n', b'e', b't', 0,
        ];
        resp.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        resp.extend_from_slice(rdata);

        server.send_to(&resp, peer).expect("send dns response");
    });

    let resolver = SystemUdpCnameResolver::with_nameservers(vec![addr], Duration::from_secs(2));
    let resolved = resolver
        .resolve_cname("metrics.site.com")
        .expect("udp resolve")
        .expect("cname present");
    assert_eq!(resolved.canonical_name, "vendor-tracker.net");
    assert_eq!(resolved.ttl, Duration::from_secs(180));

    handle.join().expect("udp mock server thread");

    // Verify wire encoder + malformed packet protection
    let q = encode_cname_query(0x1234, "metrics.site.com").expect("encode query");
    assert_eq!(&q[0..2], &0x1234u16.to_be_bytes());
    assert!(parse_cname_response(0x1234, "metrics.site.com", &[0, 1, 2]).is_err());
}

// ===========================================================================
// Layer 4: Pre-Parse Scriptlets, YouTube InnerTube Pruning & SponsorBlock
// ===========================================================================

#[test]
fn layer4_pre_parse_scriptlets_engine_and_builder() {
    let shield = Shield::with_builtin_rules();

    let yt_bundle = shield.pre_parse_scriptlets("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    assert!(yt_bundle.has_scriptlets);
    assert!(yt_bundle.js.contains("function jsonPrune"));
    assert!(yt_bundle.js.contains("adPlacements playerAds adSlots"));
    assert!(yt_bundle.js.contains("function setConstant"));

    let anti_adblock = shield.pre_parse_scriptlets("https://anti-adblock.example/article");
    assert!(anti_adblock.has_scriptlets);
    assert!(anti_adblock.js.contains("function abortOnPropertyRead"));
    assert!(anti_adblock.js.contains("function abortCurrentScript"));
    assert!(anti_adblock.js.contains("function setConstant"));

    // Programmatic payload builder covering all 4 scriptlets + safe escaping
    let custom = build_pre_parse_payload(&[
        ScriptletCall::SetConstant {
            path: "window.adBlockDetected".to_owned(),
            value: "false".to_owned(),
        },
        ScriptletCall::AbortOnPropertyRead {
            path: "adBlockerTrap".to_owned(),
        },
        ScriptletCall::AbortCurrentScript {
            target: "document.createElement".to_owned(),
            needle: Some("</script>alert('x')".to_owned()),
            context: None,
        },
        ScriptletCall::JsonPrune {
            prune_paths: vec!["adPlacements".to_owned(), "playerAds".to_owned()],
            needle_paths: vec!["videoDetails".to_owned()],
        },
    ]);
    assert!(custom.has_scriptlets);
    assert!(
        custom
            .js
            .contains("setConstant(\"window.adBlockDetected\", \"false\")")
    );
    assert!(custom.js.contains("abortOnPropertyRead(\"adBlockerTrap\")"));
    assert!(!custom.js.contains("</script>"));
    assert!(custom.js.contains("<\\/script>"));
    assert!(
        custom
            .js
            .contains("jsonPrune(\"adPlacements playerAds\", \"videoDetails\")")
    );

    // Shield Off disables pre-parse scriptlets
    shield.set_host_mode("www.youtube.com", ShieldMode::Off);
    assert!(
        !shield
            .pre_parse_scriptlets("https://www.youtube.com/watch?v=abc")
            .has_scriptlets
    );
}

#[test]
fn layer4_youtube_player_json_pruner_strips_ads_preserves_video_metadata() {
    assert!(is_youtube_player_endpoint(
        "https://www.youtube.com/youtubei/v1/player?prettyPrint=false"
    ));
    assert!(!is_youtube_player_endpoint(
        "https://example.com/youtubei/v1/player"
    ));

    let raw_player_json = r#"{
        "playabilityStatus": { "status": "OK" },
        "videoDetails": {
            "videoId": "dQw4w9WgXcQ",
            "title": "Demo Video",
            "lengthSeconds": "213"
        },
        "streamingData": {
            "expiresInSeconds": "21540",
            "formats": [{ "itag": 18, "url": "https://rr1---sn.googlevideo.com/videoplayback" }]
        },
        "captions": {
            "playerCaptionsTracklistRenderer": {
                "captionTracks": [{ "languageCode": "en", "name": { "simpleText": "English" } }]
            }
        },
        "chapters": [
            { "title": "Intro", "timeRangeStartMillis": 0 }
        ],
        "adPlacements": [{ "adPlacementRenderer": { "config": {} } }],
        "playerAds": [{ "playerLegacyDesktopWatchAdsRenderer": {} }],
        "adSlots": [{ "adSlotRenderer": { "id": "slot-1" } }],
        "playerResponse": {
            "adPlacements": [{ "nested": true }],
            "videoDetails": { "videoId": "nested-keep" }
        }
    }"#;

    let (pruned, stats) = prune_youtube_player_json(raw_player_json).expect("prune json");
    assert!(stats.modified);
    assert!(stats.removed_keys.contains(&"adPlacements".to_owned()));
    assert!(stats.removed_keys.contains(&"playerAds".to_owned()));
    assert!(stats.removed_keys.contains(&"adSlots".to_owned()));

    let parsed: serde_json::Value = serde_json::from_str(&pruned).expect("valid output json");
    assert!(parsed.get("adPlacements").is_none());
    assert!(parsed.get("playerAds").is_none());
    assert!(parsed.get("adSlots").is_none());
    assert!(parsed["playerResponse"].get("adPlacements").is_none());

    // Preserved essential fields!
    assert_eq!(parsed["videoDetails"]["title"], "Demo Video");
    assert_eq!(parsed["streamingData"]["formats"][0]["itag"], 18);
    assert_eq!(
        parsed["captions"]["playerCaptionsTracklistRenderer"]["captionTracks"][0]["languageCode"],
        "en"
    );
    assert_eq!(parsed["chapters"][0]["title"], "Intro");
    assert_eq!(parsed["playabilityStatus"]["status"], "OK");
    assert_eq!(
        parsed["playerResponse"]["videoDetails"]["videoId"],
        "nested-keep"
    );

    // Handles XSSI prefix cleanly
    let with_xssi = format!(")]}}'\n{raw_player_json}");
    let (pruned_xssi, xssi_stats) = prune_youtube_player_json(&with_xssi).expect("prune xssi");
    assert!(xssi_stats.modified);
    assert!(pruned_xssi.starts_with(")]}'\n"));
    let parsed_xssi: serde_json::Value =
        serde_json::from_str(pruned_xssi.strip_prefix(")]}'\n").unwrap()).unwrap();
    assert!(parsed_xssi.get("adSlots").is_none());
    assert_eq!(parsed_xssi["videoDetails"]["videoId"], "dQw4w9WgXcQ");

    // Respects ShieldMode::Off via Shield coordinator
    let shield = Shield::with_builtin_rules();
    shield.set_host_mode("www.youtube.com", ShieldMode::Off);
    let (bypassed, bypassed_stats) = shield
        .prune_youtube_player_json_for_url(
            "https://www.youtube.com/youtubei/v1/player",
            raw_player_json,
        )
        .expect("bypass");
    assert!(!bypassed_stats.modified);
    assert_eq!(bypassed, raw_player_json);
}

#[test]
fn layer4_sponsorblock_privacy_invariant_and_response_parser() {
    let video_id = "dQw4w9WgXcQ";
    let full_sha256 = compute_sha256_hex(video_id.as_bytes());
    let prefix = sponsorblock_hash_prefix(video_id).expect("hash prefix");

    // Strictly 4 lowercase hex chars matching SHA-256(video_id)[..4]
    assert_eq!(prefix.len(), SPONSORBLOCK_HASH_PREFIX_LEN);
    assert_eq!(prefix, &full_sha256[..4]);
    assert!(
        prefix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );

    let query = build_sponsorblock_query(
        video_id,
        &[SponsorCategory::Sponsor, SponsorCategory::Intro],
    )
    .expect("build query");
    assert_eq!(query.hash_prefix, prefix);
    assert!(query.url.contains(&format!("/api/skipSegments/{prefix}")));
    // CRITICAL PRIVACY INVARIANT: URL never leaks plaintext video ID or full hash!
    assert!(!query.url.contains(video_id));
    assert!(!query.url.contains(&full_sha256));
    assert!(!query.url.contains(&full_sha256[..8]));

    // Opt-in gating on ShieldConfig
    let shield = Shield::with_builtin_rules();
    assert!(
        shield
            .build_sponsorblock_query_if_enabled(video_id, &[])
            .expect("opt-in disabled")
            .is_none()
    );
    let mut cfg = shield.config();
    cfg.sponsorblock = true;
    shield.set_config(cfg);
    let opt_in_query = shield
        .build_sponsorblock_query_if_enabled(video_id, &[])
        .expect("opt-in enabled")
        .expect("query returned");
    assert_eq!(opt_in_query.hash_prefix, prefix);
    assert!(!opt_in_query.url.contains(video_id));

    // Rejects invalid video IDs
    assert!(matches!(
        sponsorblock_hash_prefix(""),
        Err(ShieldError::InvalidVideoId { .. })
    ));
    assert!(matches!(
        sponsorblock_hash_prefix("bad/id?x=1"),
        Err(ShieldError::InvalidVideoId { .. })
    ));

    // Response parser matches strictly locally on `videoID`, ignoring prefix collisions!
    let response_json = r#"[
        {
            "videoID": "otherCollisionID",
            "hash": "e939000000",
            "segments": [
                { "UUID": "u-other", "segment": [10.0, 25.0], "category": "sponsor", "actionType": "skip" }
            ]
        },
        {
            "videoID": "dQw4w9WgXcQ",
            "hash": "e939111111",
            "segments": [
                { "UUID": "u-sponsor", "segment": [60.5, 95.0], "category": "sponsor", "actionType": "skip", "videoDuration": 213.0 },
                { "UUID": "u-intro", "segment": [0.0, 12.25], "category": "intro", "actionType": "skip" },
                { "UUID": "u-bad-inverted", "segment": [50.0, 40.0], "category": "sponsor", "actionType": "skip" }
            ]
        }
    ]"#;

    let segments = parse_sponsorblock_response(video_id, response_json).expect("parse response");
    assert_eq!(segments.len(), 2);
    // Sorted by start_secs
    assert_eq!(segments[0].uuid, "u-intro");
    assert_eq!(segments[0].category, SponsorCategory::Intro);
    assert_eq!(segments[1].uuid, "u-sponsor");
    assert_eq!(segments[1].category, SponsorCategory::Sponsor);
    assert_eq!(segments[1].video_duration, Some(213.0));

    // Active skip segment lookup
    assert_eq!(
        segment_at_time(&segments, 5.0).map(|s| s.uuid.as_str()),
        Some("u-intro")
    );
    assert!(segment_at_time(&segments, 30.0).is_none());
    assert_eq!(
        segment_at_time(&segments, 75.0).map(|s| s.uuid.as_str()),
        Some("u-sponsor")
    );
}

// ===========================================================================
// Layer 5: Cosmetics, Procedural Rules & 1-Click Element Zapper
// ===========================================================================

#[test]
fn layer5_cosmetics_incremental_hiding_procedural_detection_and_zapper_undo() {
    let dir = TempDir::new().expect("tempdir");
    let custom_path = dir.path().join("custom-filters.txt");
    std::fs::write(
        &custom_path,
        "! User custom filters\nexample.com##.existing-rule\n",
    )
    .unwrap();

    let cfg = ShieldConfig::default();
    let sources = load_filter_sources(None, &cfg.lists, cfg.cookie_banners, None).unwrap();
    let shield = Shield::from_sources(cfg, sources, Some(custom_path.clone()), true);

    // 1. Domain CSS hiding at document_start
    let example_cos = shield.cosmetic_resources("https://example.com/page");
    assert!(
        example_cos
            .hide_selectors
            .contains(&".promo-banner".to_owned())
    );
    assert!(
        example_cos
            .hide_selectors
            .contains(&".existing-rule".to_owned())
    );
    assert!(example_cos.stylesheet.contains(".promo-banner"));
    assert!(!example_cos.has_procedural_rules);
    assert!(procedural_evaluator_script(&example_cos).is_none());

    // 2. Incremental generic hiding (classes + IDs incl. cookie banners)
    let inc = shield.hidden_class_id_selectors(
        "https://news.example.com/",
        ["ad-banner", "cookie-consent-banner", "article-body"],
        ["onetrust-banner-sdk", "main-content"],
        &HashSet::new(),
    );
    assert!(inc.selectors.contains(&".ad-banner".to_owned()));
    assert!(inc.selectors.contains(&".cookie-consent-banner".to_owned()));
    assert!(inc.selectors.contains(&"#onetrust-banner-sdk".to_owned()));
    assert!(!inc.selectors.contains(&".article-body".to_owned()));
    assert!(inc.stylesheet.contains("display: none !important"));

    // 3. Procedural rule detection & host-scoped procedural evaluator
    assert!(detect_procedural_selector("article:has-text(Sponsored)"));
    assert!(detect_procedural_selector("shreddit-ad-post:upward(1)"));
    assert!(detect_procedural_selector(
        ".card:matches-css(background-color: yellow)"
    ));
    assert!(detect_procedural_selector(".nag-modal:remove()"));
    assert!(!detect_procedural_selector("div.sidebar > .promo"));

    let feed_cos = shield.cosmetic_resources("https://feed.example/home");
    assert!(feed_cos.has_procedural_rules);
    let eval_js = procedural_evaluator_script(&feed_cos).expect("procedural evaluator loaded");
    assert!(eval_js.contains("has-text"));
    assert!(eval_js.contains("Sponsored"));

    // 4. 1-click Element Zapper append + hot rebuild + one-step undo
    let zapped = shield
        .zap_selector("https://docs.example.com:443/guide", ".sidebar-promo")
        .expect("zap selector");
    assert_eq!(zapped.host, "docs.example.com");
    assert_eq!(zapped.selector, ".sidebar-promo");
    assert_eq!(zapped.filter_rule, "docs.example.com##.sidebar-promo");

    // Immediately active in live engine via atomic ArcSwap rebuild!
    let docs_cos = shield.cosmetic_resources("https://docs.example.com/guide");
    assert!(
        docs_cos
            .hide_selectors
            .contains(&".sidebar-promo".to_owned())
    );

    // Persisted cleanly in custom-filters.txt alongside existing rules
    let file_after_zap = std::fs::read_to_string(&custom_path).unwrap();
    assert!(file_after_zap.contains("example.com##.existing-rule"));
    assert!(file_after_zap.contains("docs.example.com##.sidebar-promo"));

    // One-step undo removes the zapped rule from custom-filters.txt & hot-swaps engine
    let undone = shield
        .undo_last_zap()
        .expect("undo zap")
        .expect("entry popped");
    assert_eq!(undone, zapped);
    let file_after_undo = std::fs::read_to_string(&custom_path).unwrap();
    assert!(file_after_undo.contains("example.com##.existing-rule"));
    assert!(!file_after_undo.contains("docs.example.com##.sidebar-promo"));
    let docs_cos_after = shield.cosmetic_resources("https://docs.example.com/guide");
    assert!(
        !docs_cos_after
            .hide_selectors
            .contains(&".sidebar-promo".to_owned())
    );

    // Allow-host rule formatting helper
    assert_eq!(
        format_allow_host_rule("cdn.example.com", "app.example.com").unwrap(),
        "@@||cdn.example.com^$domain=app.example.com"
    );

    // Shield Off disables cosmetics on that host
    shield.set_host_mode("example.com", ShieldMode::Off);
    assert!(
        shield
            .cosmetic_resources("https://example.com/page")
            .hide_selectors
            .is_empty()
    );
}

// ===========================================================================
// Layer 6: Pragmatic Anti-Fingerprinting Policy
// ===========================================================================

#[test]
fn layer6_anti_fingerprinting_policy_and_farbling_seed() {
    let shield = Shield::with_builtin_rules();
    let seed_a = [0x42u8; 32];
    let seed_b = [0x99u8; 32];

    let std_policy = shield.anti_fingerprint_policy("example.com", false, Some(seed_a));
    assert!(is_standard_chrome_linux_ua(&std_policy.user_agent));
    assert!(
        !std_policy
            .user_agent
            .to_ascii_lowercase()
            .contains("omasium")
    );
    assert_eq!(
        std_policy.cookie_storage,
        CookieStoragePolicy::StandardPartitioned
    );
    assert_eq!(
        std_policy.webrtc_ip_policy,
        WebRtcIpPolicy::DefaultPublicInterfaceOnly
    );
    assert!(std_policy.send_gpc);
    assert_eq!(std_policy.farbling.level, FarblingLevel::Off);

    // Private window enables subtle session farbling even in Standard mode
    let priv_policy = shield.anti_fingerprint_policy("example.com", true, Some(seed_a));
    assert_eq!(priv_policy.farbling.level, FarblingLevel::SessionSubtle);
    assert!(
        priv_policy.farbling.canvas && priv_policy.farbling.audio && priv_policy.farbling.webgl
    );

    // Strict mode enables strict 3p blocking, DisableNonProxiedUdp, and session farbling
    shield.set_host_mode("news.example.com", ShieldMode::Strict);
    let strict_policy = shield.anti_fingerprint_policy("news.example.com", false, Some(seed_a));
    assert_eq!(
        strict_policy.cookie_storage,
        CookieStoragePolicy::StrictBlockThirdParty
    );
    assert_eq!(
        strict_policy.webrtc_ip_policy,
        WebRtcIpPolicy::DisableNonProxiedUdp
    );
    assert_eq!(strict_policy.farbling.level, FarblingLevel::SessionSubtle);
    assert!(is_standard_chrome_linux_ua(&strict_policy.user_agent));

    // Off mode keeps standard Chrome Linux UA while disabling restrictions
    let off_policy = AntiFingerprintPolicy::for_mode(ShieldMode::Off, false, Some(seed_a));
    assert_eq!(off_policy.cookie_storage, CookieStoragePolicy::Unrestricted);
    assert_eq!(off_policy.webrtc_ip_policy, WebRtcIpPolicy::Default);
    assert!(!off_policy.send_gpc);
    assert!(is_standard_chrome_linux_ua(&off_policy.user_agent));

    // Farbling determinism: same (seed, domain) matches; different domain or session differs
    let tok1 = derive_domain_farbling_token(&seed_a, "example.com");
    let tok2 = derive_domain_farbling_token(&seed_a, "EXAMPLE.COM.");
    let tok_other_domain = derive_domain_farbling_token(&seed_a, "other.com");
    let tok_other_session = derive_domain_farbling_token(&seed_b, "example.com");
    assert_eq!(tok1, tok2);
    assert_ne!(tok1, tok_other_domain);
    assert_ne!(tok1, tok_other_session);

    let noise = derive_farbling_noise_unit(&seed_a, "example.com", "canvas");
    assert!((-1.0..=1.0).contains(&noise));
}

// ===========================================================================
// Binary `.dat` Snapshots, Atomic Hot-Swap & ETag/SHA-256 Update Verification
// ===========================================================================

#[test]
fn snapshot_dat_roundtrip_corruption_rejection_and_atomic_hot_swap() {
    let dir = TempDir::new().expect("tempdir");
    let dat_path = dir.path().join("engine.dat");

    let shield = Shield::with_builtin_rules();
    let written_bytes = shield.save_snapshot(&dat_path).expect("save engine.dat");
    assert!(written_bytes > 64);

    // Cold load from `.dat` snapshot
    let loaded = Shield::from_snapshot_or_compile(
        Some(&dat_path),
        None,
        None,
        ShieldConfig::default(),
        true,
    )
    .expect("load from dat");
    assert_eq!(
        loaded.check_network_request(
            "https://doubleclick.net/ad.js",
            "https://news.example.com/",
            "script",
        ),
        NetworkDecision::Cancel
    );
    assert!(matches!(
        loaded.check_network_request(
            "https://www.googletagmanager.com/gtag/js",
            "https://shop.example.com/",
            "script",
        ),
        NetworkDecision::RedirectSurrogate { .. }
    ));

    // Corrupt checksum rejected
    let mut corrupt = std::fs::read(&dat_path).unwrap();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xff;
    assert!(matches!(
        deserialize_engine_dat(&corrupt, omasium_shield::builtin_resources()),
        Err(ShieldError::SnapshotDeserialize(_))
    ));

    // Concurrent lock-free ArcSwap hot-swap stress test
    let shield_arc = Arc::new(Shield::with_builtin_rules());
    let stop = Arc::new(AtomicBool::new(false));
    let reader_shield = Arc::clone(&shield_arc);
    let reader_stop = Arc::clone(&stop);

    let reader = std::thread::spawn(move || {
        let mut saw_new_block = false;
        while !reader_stop.load(Ordering::Relaxed) {
            let decision = reader_shield.check_network_request(
                "https://hot-swapped-ad.example/script.js",
                "https://site.example/",
                "script",
            );
            if decision == NetworkDecision::Cancel {
                saw_new_block = true;
            }
        }
        saw_new_block
    });

    assert_eq!(
        shield_arc.check_network_request(
            "https://hot-swapped-ad.example/script.js",
            "https://site.example/",
            "script",
        ),
        NetworkDecision::Allow
    );

    let new_engine = compile_engine(
        &[FilterListSource {
            id: "hot-swap".to_owned(),
            title: None,
            text: "||hot-swapped-ad.example^\n".to_owned(),
        }],
        omasium_shield::builtin_resources(),
        true,
    );
    shield_arc.swap_engine(new_engine);
    std::thread::sleep(Duration::from_millis(5));
    stop.store(true, Ordering::Relaxed);
    let saw_new = reader.join().expect("reader thread");
    assert!(saw_new, "concurrent reader must observe hot-swapped engine");
}

#[test]
fn filter_list_etag_and_sha256_update_verification() {
    let body = b"! Title: EasyList\n||tracker.test^\n||ads.test^\n";
    let sha = compute_sha256_hex(body);
    assert!(verify_sha256_hex(body, &sha).is_ok());
    assert!(verify_sha256_hex(body, &sha.to_uppercase()).is_ok());

    let req = build_update_request(
        "easylist",
        "https://easylist.to/easylist/easylist.txt",
        Some("\"etag-v1\""),
        Some(&sha),
    );
    assert!(!req.send_cookies);
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "If-None-Match" && v == "\"etag-v1\"")
    );
    assert!(
        req.headers
            .iter()
            .any(|(k, v)| k == "User-Agent" && is_standard_chrome_linux_ua(v))
    );

    // 304 Not Modified
    let not_mod = validate_filter_list_update(
        &req,
        &FilterListUpdateResponse {
            status_code: 304,
            etag: Some("\"etag-v1\"".to_owned()),
            body: None,
        },
    )
    .expect("304 valid");
    assert_eq!(not_mod, FilterListUpdateOutcome::NotModified);

    // 200 OK with valid SHA-256
    let updated = validate_filter_list_update(
        &req,
        &FilterListUpdateResponse {
            status_code: 200,
            etag: Some("\"etag-v2\"".to_owned()),
            body: Some(body.to_vec()),
        },
    )
    .expect("200 valid");
    match updated {
        FilterListUpdateOutcome::Updated {
            etag,
            sha256,
            rule_count,
            ..
        } => {
            assert_eq!(etag.as_deref(), Some("\"etag-v2\""));
            assert_eq!(sha256, sha);
            assert_eq!(rule_count, 2);
        }
        other => panic!("expected Updated, got {other:?}"),
    }

    // 200 OK with tampered bytes rejected by SHA-256 check
    let tampered = validate_filter_list_update(
        &req,
        &FilterListUpdateResponse {
            status_code: 200,
            etag: Some("\"etag-bad\"".to_owned()),
            body: Some(b"||tampered.test^\n".to_vec()),
        },
    );
    assert!(matches!(tampered, Err(ShieldError::Sha256Mismatch { .. })));

    // Cookie banners toggle excludes fanboy-cookie list
    let lists = ShieldConfig::default().lists;
    let without_cookie = load_filter_sources(None, &lists, false, None).unwrap();
    assert!(!without_cookie.iter().any(|s| s.id == "fanboy-cookie"));
}

// ===========================================================================
// Performance Gate Microbenchmark (`BWB-1664`, `docs/shield.md` §6)
// ===========================================================================

#[test]
fn performance_gate_network_p99_under_150us_and_dat_load_under_20ms() {
    // Build a realistic multi-thousand-rule filter list combining all 6 curated lists
    // plus 5,000 synthetic domain network rules and 1,000 cosmetic rules.
    let cfg = ShieldConfig::default();
    let mut sources = load_filter_sources(None, &cfg.lists, true, None).unwrap();

    let mut synthetic_rules = String::with_capacity(5000 * 32);
    for i in 0..5000 {
        use std::fmt::Write as _;
        let _ = writeln!(synthetic_rules, "||tracker-{i:04}.adnetwork.example^");
    }
    for i in 0..1000 {
        use std::fmt::Write as _;
        let _ = writeln!(synthetic_rules, "##.synthetic-ad-slot-{i:04}");
    }
    sources.push(FilterListSource {
        id: "benchmark-synthetic".to_owned(),
        title: Some("Benchmark Synthetic Rules".to_owned()),
        text: synthetic_rules,
    });

    let compiled = compile_engine(&sources, omasium_shield::builtin_resources(), true);
    let dat_bytes = serialize_engine_dat(&compiled);
    assert!(
        dat_bytes.len() > 50_000,
        "expected substantial .dat snapshot"
    );

    // 1. Cold `.dat` snapshot load latency gate: < 20 ms
    let load_start = Instant::now();
    let deserialized =
        deserialize_engine_dat(&dat_bytes, omasium_shield::builtin_resources()).expect("load dat");
    let dat_load_elapsed = load_start.elapsed();
    assert!(
        dat_load_elapsed < Duration::from_millis(20),
        ".dat snapshot load took {:?}, exceeding 20 ms gate",
        dat_load_elapsed
    );

    let shield = Shield::with_builtin_rules();
    shield.swap_engine(deserialized);

    // 2. Lock-free `check_network_request` p99 latency gate: < 0.15 ms (150 µs)
    let probe_cases = [
        (
            "https://doubleclick.net/pagead/ads.js",
            "https://news.example.com/world",
            "script",
        ),
        (
            "https://tracker-4242.adnetwork.example/collect",
            "https://news.example.com/world",
            "xmlhttprequest",
        ),
        (
            "https://www.googletagmanager.com/gtag/js?id=G-ABC",
            "https://shop.example.com/cart",
            "script",
        ),
        (
            "https://assets.example.com/static/bundle.js",
            "https://example.com/dashboard",
            "script",
        ),
        (
            "https://cdn.github.com/avatars/u/1234",
            "https://github.com/bowerbird-si/omasium",
            "image",
        ),
        (
            "https://popunder-demo.example/page",
            "https://popunder-demo.example/page",
            "document",
        ),
    ];

    // Warm up branch predictors / allocator / PSL caches
    for _ in 0..100 {
        for (url, source, rtype) in probe_cases {
            let _ = shield.check_network_request(url, source, rtype);
        }
    }

    let sample_count = 1_800usize;
    let mut durations_ns = Vec::with_capacity(sample_count);
    for i in 0..sample_count {
        let (url, source, rtype) = probe_cases[i % probe_cases.len()];
        let t0 = Instant::now();
        let decision = shield.check_network_request(url, source, rtype);
        let dt = t0.elapsed();
        std::hint::black_box(decision);
        durations_ns.push(dt.as_nanos());
    }

    durations_ns.sort_unstable();
    let p50_ns = durations_ns[sample_count / 2];
    let p99_idx = ((sample_count as f64) * 0.99).ceil() as usize - 1;
    let p99_ns = durations_ns[p99_idx.min(sample_count - 1)];

    eprintln!(
        "omasium-shield benchmark: dat_size={} B, dat_load={:?}, check_network_request p50={:.3} ms, p99={:.3} ms",
        dat_bytes.len(),
        dat_load_elapsed,
        (p50_ns as f64) / 1_000_000.0,
        (p99_ns as f64) / 1_000_000.0,
    );

    assert!(
        p99_ns < 150_000,
        "check_network_request p99 latency was {:.3} ms ({p99_ns} ns), exceeding 0.15 ms (150_000 ns) gate",
        (p99_ns as f64) / 1_000_000.0
    );
}

#[test]
fn edge_cases_multihop_cname_procedural_operators_zapper_validation_and_disk_lists() {
    // 1. Multi-hop CNAME chain resolution + min TTL + pointer-loop protection
    let mut pkt = Vec::new();
    let txid: u16 = 0x7777;
    pkt.extend_from_slice(&txid.to_be_bytes());
    pkt.extend_from_slice(&0x8180u16.to_be_bytes()); // response, NOERROR
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    pkt.extend_from_slice(&2u16.to_be_bytes()); // ANCOUNT=2
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    // Question: metrics.site.com (at offset 12)
    let q_name: &[u8] = &[
        7, b'm', b'e', b't', b'r', b'i', b'c', b's', 4, b's', b'i', b't', b'e', 3, b'c', b'o',
        b'm', 0,
    ];
    pkt.extend_from_slice(q_name);
    pkt.extend_from_slice(&5u16.to_be_bytes()); // CNAME
    pkt.extend_from_slice(&1u16.to_be_bytes()); // IN

    // Answer 1: metrics.site.com -> relay.cdn.net (TTL=300)
    pkt.extend_from_slice(&[0xc0, 0x0c]);
    pkt.extend_from_slice(&5u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&300u32.to_be_bytes());
    let hop1: &[u8] = &[
        5, b'r', b'e', b'l', b'a', b'y', 3, b'c', b'd', b'n', 3, b'n', b'e', b't', 0,
    ];
    pkt.extend_from_slice(&(hop1.len() as u16).to_be_bytes());
    let hop1_offset = pkt.len() as u16;
    pkt.extend_from_slice(hop1);

    // Answer 2: relay.cdn.net -> vendor-tracker.net (TTL=90)
    pkt.extend_from_slice(&(0xc000u16 | hop1_offset).to_be_bytes());
    pkt.extend_from_slice(&5u16.to_be_bytes());
    pkt.extend_from_slice(&1u16.to_be_bytes());
    pkt.extend_from_slice(&90u32.to_be_bytes());
    let hop2: &[u8] = &[
        14, b'v', b'e', b'n', b'd', b'o', b'r', b'-', b't', b'r', b'a', b'c', b'k', b'e', b'r', 3,
        b'n', b'e', b't', 0,
    ];
    pkt.extend_from_slice(&(hop2.len() as u16).to_be_bytes());
    pkt.extend_from_slice(hop2);

    let chain = parse_cname_response(txid, "metrics.site.com", &pkt)
        .expect("parse chain")
        .expect("resolved");
    assert_eq!(chain.canonical_name, "vendor-tracker.net");
    assert_eq!(chain.ttl, Duration::from_secs(90));

    // Malicious self-referential DNS pointer loop at offset 12 -> 0xC00C
    let mut loop_pkt = vec![
        0x77, 0x77, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0, 0x0c, 0, 5, 0, 1,
    ];
    assert!(parse_cname_response(txid, "metrics.site.com", &loop_pkt).is_err());
    loop_pkt[0] = 0x00;
    assert!(parse_cname_response(txid, "metrics.site.com", &loop_pkt).is_err());

    // 2. All 4 procedural operators (:has-text, :upward, :matches-css, :remove)
    let shield = Shield::with_builtin_rules();
    for (url, expected_token) in [
        ("https://feed.example/", "has-text"),
        ("https://reddit.example/", "upward"),
        ("https://cards.example/", "matches-css"),
        ("https://promo.example/", "remove"),
    ] {
        let bundle = shield.cosmetic_resources(url);
        assert!(
            bundle.has_procedural_rules,
            "expected procedural rules on {url}"
        );
        let js = procedural_evaluator_script(&bundle).expect("procedural evaluator");
        assert!(
            js.contains(expected_token),
            "expected evaluator on {url} to contain {expected_token}"
        );
    }

    // 3. Nested bounce trackers & non-HTTP schemes untouched
    let nested = "https://l.facebook.com/l.php?u=https%3A%2F%2Fout.reddit.com%2Ft3_1%3Furl%3Dhttp%253A%252F%252Fexample.org%252Fread%253Futm_campaign%253Ddouble";
    let nested_clean = clean_url(nested, UrlHygieneConfig::default());
    assert_eq!(nested_clean.url, "https://example.org/read");
    assert!(nested_clean.upgraded_to_https);

    for non_http in ["omasium://about", "about:blank", "file:///etc/hosts"] {
        let unchanged = clean_url(non_http, UrlHygieneConfig::default());
        assert_eq!(unchanged.url, non_http);
        assert!(!unchanged.changed);
    }

    // 4. Multi-step Element Zapper undo + newline injection rejection
    let dir = TempDir::new().expect("tempdir");
    let custom_path = dir.path().join("custom-filters.txt");
    let lists_dir = dir.path().join("lists");
    std::fs::create_dir_all(&lists_dir).unwrap();
    std::fs::write(lists_dir.join("easylist.txt"), "||disk-list-ad.example^\n").unwrap();

    let cfg = ShieldConfig::default();
    let disk_sources =
        load_filter_sources(Some(&lists_dir), &cfg.lists, true, None).expect("load disk lists");
    let disk_shield =
        Shield::from_sources(cfg.clone(), disk_sources, Some(custom_path.clone()), true);
    assert_eq!(
        disk_shield.check_network_request(
            "https://disk-list-ad.example/a.js",
            "https://site.example/",
            "script",
        ),
        NetworkDecision::Cancel
    );

    assert!(matches!(
        disk_shield.zap_selector("example.com", ".bad\n*##body"),
        Err(ShieldError::InvalidSelector { .. })
    ));
    assert!(matches!(
        disk_shield.zap_selector("bad host", ".promo"),
        Err(ShieldError::InvalidHost { .. })
    ));

    let z1 = disk_shield
        .zap_selector("example.com", ".first-zap")
        .unwrap();
    let z2 = disk_shield
        .zap_selector("example.com", ".second-zap")
        .unwrap();
    assert_eq!(disk_shield.undo_last_zap().unwrap(), Some(z2));
    assert!(
        disk_shield
            .cosmetic_resources("https://example.com/")
            .hide_selectors
            .contains(&".first-zap".to_owned())
    );
    assert!(
        !disk_shield
            .cosmetic_resources("https://example.com/")
            .hide_selectors
            .contains(&".second-zap".to_owned())
    );
    assert_eq!(disk_shield.undo_last_zap().unwrap(), Some(z1));
    assert_eq!(disk_shield.undo_last_zap().unwrap(), None);

    // 5. Snapshot bytes constructor + load_and_swap_snapshot + update_base_sources_and_swap
    let snap_bytes = disk_shield.serialize_snapshot();
    let from_bytes = Shield::from_snapshot_bytes(&snap_bytes, cfg, None).expect("from bytes");
    assert_eq!(
        from_bytes.check_network_request(
            "https://disk-list-ad.example/a.js",
            "https://site.example/",
            "script",
        ),
        NetworkDecision::Cancel
    );
    let snap_file = dir.path().join("swap.dat");
    disk_shield.save_snapshot(&snap_file).unwrap();
    from_bytes.load_and_swap_snapshot(&snap_file).unwrap();
    from_bytes
        .update_base_sources_and_swap(vec![FilterListSource {
            id: "updated".to_owned(),
            title: None,
            text: "||updated-ad.example^\n".to_owned(),
        }])
        .unwrap();
    assert_eq!(
        from_bytes.check_network_request(
            "https://updated-ad.example/x.js",
            "https://site.example/",
            "script",
        ),
        NetworkDecision::Cancel
    );
}
