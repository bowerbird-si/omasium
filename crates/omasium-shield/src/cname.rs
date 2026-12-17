//! Layer 3: Bounded Async CNAME Uncloaking Cache & DNS Resolver (`BWB-1660`).
//!
//! Defeats first-party disguised trackers (e.g., `metrics.site.com` -> `vendor-tracker.net`)
//! by probing 3rd-level+ subdomains through a bounded LRU+TTL CNAME cache and matching
//! canonical targets against `adblock-rust` before cookies are sent.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};

use adblock::Engine;
use adblock::request::Request;
use parking_lot::Mutex;
use thiserror::Error;
use url::Url;

use crate::types::normalize_host;
use crate::url_hygiene::is_https_upgrade_exempt;

/// Result of resolving a hostname's canonical CNAME target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CnameRecord {
    pub canonical_name: String,
    pub ttl: Duration,
}

/// Errors produced by a [`CnameResolver`].
#[derive(Debug, Error)]
pub enum CnameError {
    #[error("DNS I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid DNS hostname '{0}'")]
    InvalidHostname(String),

    #[error("malformed DNS packet: {0}")]
    ProtocolError(String),

    #[error("no DNS nameservers configured")]
    NoNameserver,
}

/// Mockable DNS CNAME resolution backend (`docs/shield.md` §2 Layer 3).
pub trait CnameResolver: Send + Sync {
    /// Resolve the canonical CNAME chain target for `hostname`, returning `Ok(None)` when
    /// the hostname has no CNAME record.
    fn resolve_cname(&self, hostname: &str) -> Result<Option<CnameRecord>, CnameError>;
}

/// Configuration for [`CnameCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CnameCacheConfig {
    /// Maximum number of host entries retained (LRU eviction when exceeded).
    pub max_entries: usize,
    /// Minimum TTL clamp for positive CNAME records.
    pub min_ttl: Duration,
    /// Maximum TTL clamp for positive CNAME records.
    pub max_ttl: Duration,
    /// Negative cache TTL when a hostname has no CNAME record.
    pub negative_ttl: Duration,
}

impl Default for CnameCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 2048,
            min_ttl: Duration::from_secs(30),
            max_ttl: Duration::from_secs(3600),
            negative_ttl: Duration::from_secs(300),
        }
    }
}

#[derive(Clone, Debug)]
struct CacheEntry {
    canonical_name: Option<String>,
    expires_at: Instant,
    lru_seq: u64,
}

#[derive(Debug)]
struct LruState {
    entries: HashMap<String, CacheEntry>,
    order: BTreeSet<(u64, String)>,
    next_seq: u64,
}

/// Bounded LRU + TTL cache for CNAME uncloaking records (supports negative caching).
#[derive(Debug)]
pub struct CnameCache {
    config: CnameCacheConfig,
    state: Mutex<LruState>,
}

impl CnameCache {
    pub fn new(config: CnameCacheConfig) -> Self {
        Self {
            config: CnameCacheConfig {
                max_entries: config.max_entries.max(1),
                ..config
            },
            state: Mutex::new(LruState {
                entries: HashMap::new(),
                order: BTreeSet::new(),
                next_seq: 1,
            }),
        }
    }

    /// Look up `host` at the current wall-clock `Instant::now()`.
    ///
    /// Returns:
    /// - `Some(Some(canonical_name))` on positive cache hit
    /// - `Some(None)` on negative cache hit (host confirmed to have no CNAME)
    /// - `None` on cache miss or expired entry
    pub fn get(&self, host: &str) -> Option<Option<String>> {
        self.get_at(host, Instant::now())
    }

    /// Deterministic lookup at synthetic timestamp `now` (for unit tests without sleeps).
    pub fn get_at(&self, host: &str, now: Instant) -> Option<Option<String>> {
        let key = normalize_host(host);
        let mut state = self.state.lock();
        let expired = state
            .entries
            .get(&key)
            .map(|entry| entry.expires_at <= now)?;
        if expired {
            if let Some(removed) = state.entries.remove(&key) {
                state.order.remove(&(removed.lru_seq, key));
            }
            return None;
        }

        let new_seq = state.next_seq;
        state.next_seq = state.next_seq.wrapping_add(1);
        let (old_seq, canonical) = {
            let entry = state.entries.get_mut(&key)?;
            let old = entry.lru_seq;
            entry.lru_seq = new_seq;
            (old, entry.canonical_name.clone())
        };
        state.order.remove(&(old_seq, key.clone()));
        state.order.insert((new_seq, key));
        Some(canonical)
    }

    /// Insert a positive or negative CNAME entry using `Instant::now()`.
    pub fn insert(&self, host: &str, record: Option<CnameRecord>) {
        self.insert_at(host, record, Instant::now());
    }

    /// Deterministic insert at synthetic timestamp `now`.
    pub fn insert_at(&self, host: &str, record: Option<CnameRecord>, now: Instant) {
        let key = normalize_host(host);
        if key.is_empty() {
            return;
        }
        let (canonical_name, ttl) = match record {
            Some(rec) => {
                let clamped = rec.ttl.clamp(self.config.min_ttl, self.config.max_ttl);
                (Some(normalize_host(&rec.canonical_name)), clamped)
            }
            None => (None, self.config.negative_ttl),
        };

        let mut state = self.state.lock();
        if let Some(prev) = state.entries.remove(&key) {
            state.order.remove(&(prev.lru_seq, key.clone()));
        }

        while state.entries.len() >= self.config.max_entries {
            let Some(oldest) = state.order.pop_first() else {
                break;
            };
            state.entries.remove(&oldest.1);
        }

        let seq = state.next_seq;
        state.next_seq = state.next_seq.wrapping_add(1);
        state.order.insert((seq, key.clone()));
        state.entries.insert(
            key,
            CacheEntry {
                canonical_name,
                expires_at: now + ttl,
                lru_seq: seq,
            },
        );
    }

    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.state.lock().entries.is_empty()
    }

    pub fn clear(&self) {
        let mut state = self.state.lock();
        state.entries.clear();
        state.order.clear();
    }
}

/// Non-blocking cache probe result for the CEF IO thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CnameLookupState {
    /// Host is not a 3rd-level+ candidate (apex domain, IP, localhost, `.local`, `.ts.net`).
    Skipped,
    /// Cache hit (`Some(canonical_target)` or `None` for confirmed non-CNAME).
    Hit(Option<String>),
    /// Cache miss; an async background lookup has been scheduled (or is already in-flight).
    Pending,
}

/// Matched CNAME uncloaking block metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CnameBlockMatch {
    pub original_host: String,
    pub canonical_host: String,
    pub rewritten_url: String,
    pub matched_rule: Option<String>,
}

/// Bounded async CNAME uncloaking coordinator.
pub struct CnameUncloaker {
    resolver: Arc<dyn CnameResolver>,
    cache: Arc<CnameCache>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    max_in_flight: usize,
}

impl CnameUncloaker {
    pub fn new(resolver: Arc<dyn CnameResolver>, cache_config: CnameCacheConfig) -> Self {
        Self {
            resolver,
            cache: Arc::new(CnameCache::new(cache_config)),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            max_in_flight: 64,
        }
    }

    pub fn with_max_in_flight(mut self, max_in_flight: usize) -> Self {
        self.max_in_flight = max_in_flight.max(1);
        self
    }

    pub fn cache(&self) -> &CnameCache {
        &self.cache
    }

    /// Synchronously resolve a 3rd-level+ subdomain's CNAME target through the bounded cache.
    pub fn resolve_sync(&self, host: &str) -> Result<Option<String>, CnameError> {
        let normalized = normalize_host(host);
        if !is_cname_uncloak_candidate(&normalized) {
            return Ok(None);
        }

        if let Some(cached) = self.cache.get(&normalized) {
            return Ok(cached);
        }

        let resolved = self.resolver.resolve_cname(&normalized)?;
        let target = resolved.as_ref().map(|r| normalize_host(&r.canonical_name));
        self.cache.insert(&normalized, resolved);
        Ok(target)
    }

    /// Non-blocking cache probe intended for the CEF IO thread.
    ///
    /// On a cache miss, schedules a deduplicated bounded background thread lookup so the
    /// IO thread never blocks on DNS round-trips.
    pub fn lookup_cached_or_prefetch(&self, host: &str) -> CnameLookupState {
        let normalized = normalize_host(host);
        if !is_cname_uncloak_candidate(&normalized) {
            return CnameLookupState::Skipped;
        }

        if let Some(cached) = self.cache.get(&normalized) {
            return CnameLookupState::Hit(cached);
        }

        {
            let mut in_flight = self.in_flight.lock();
            if in_flight.contains(&normalized) || in_flight.len() >= self.max_in_flight {
                return CnameLookupState::Pending;
            }
            in_flight.insert(normalized.clone());
        }

        let resolver = Arc::clone(&self.resolver);
        let cache = Arc::clone(&self.cache);
        let in_flight = Arc::clone(&self.in_flight);
        let host_for_err = normalized.clone();
        let host_owned = normalized;

        let spawn_res = std::thread::Builder::new()
            .name("omasium-cname".to_owned())
            .spawn(move || {
                if let Ok(record) = resolver.resolve_cname(&host_owned) {
                    cache.insert(&host_owned, record);
                }
                in_flight.lock().remove(&host_owned);
            });

        if spawn_res.is_err() {
            self.in_flight.lock().remove(&host_for_err);
        }

        CnameLookupState::Pending
    }

    /// Evaluate whether `canonical_host` (resolved from `original_url`) matches a blocking
    /// rule in `engine` (e.g., first-party subdomain `metrics.site.com` cloaking
    /// `vendor-tracker.net`).
    pub fn evaluate_canonical_target(
        engine: &Engine,
        original_url: &str,
        source_url: &str,
        resource_type: &str,
        method: &str,
        canonical_host: &str,
    ) -> Option<CnameBlockMatch> {
        let parsed_orig = Url::parse(original_url).ok()?;
        let original_host = parsed_orig.host_str().map(normalize_host)?;
        let canonical = normalize_host(canonical_host);
        if canonical.is_empty() || canonical == original_host {
            return None;
        }

        let rewritten_url = rewrite_url_host(original_url, &canonical)?;
        let req = Request::new(&rewritten_url, source_url, resource_type, method).ok()?;
        let result = engine.check_network_request(&req);
        if result.should_block() {
            let matched_rule = result.filter.and_then(|info| info.raw_line);
            Some(CnameBlockMatch {
                original_host,
                canonical_host: canonical,
                rewritten_url,
                matched_rule,
            })
        } else {
            None
        }
    }
}

/// Returns `true` ONLY for 3rd-level+ subdomains that are valid CNAME uncloaking candidates.
///
/// Rejects:
/// - Empty strings, IPv4/IPv6 literals
/// - `localhost`, `*.local`, `*.ts.net`, `*.home.arpa`
/// - Apex / eTLD+1 domains (e.g. `example.com`, `example.co.uk`)
pub fn is_cname_uncloak_candidate(raw_host: &str) -> bool {
    let host = normalize_host(raw_host);
    if host.is_empty() || host.parse::<IpAddr>().is_ok() || is_https_upgrade_exempt(&host) {
        return false;
    }

    // Must have at least 3 dot-separated non-empty labels (e.g., `metrics.site.com`).
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 3 || labels.iter().any(|l| l.is_empty()) {
        return false;
    }

    // Confirm via adblock's embedded PSL resolver that `host` has a subdomain beyond eTLD+1
    // (rejects 3-label apex domains like `example.co.uk`).
    let synthetic = format!("https://{host}/");
    match adblock::url_parser::parse_url(&synthetic) {
        Some(parsed) => {
            let parsed_host = parsed.hostname().trim_end_matches('.');
            let parsed_domain = parsed.domain().trim_end_matches('.');
            !parsed_domain.is_empty() && parsed_host != parsed_domain
        }
        None => false,
    }
}

/// Rewrite the host of `raw_url` to `new_host`, preserving scheme, port, path, and query.
pub fn rewrite_url_host(raw_url: &str, new_host: &str) -> Option<String> {
    let mut parsed = Url::parse(raw_url).ok()?;
    parsed.set_host(Some(new_host)).ok()?;
    Some(parsed.into())
}

// ---------------------------------------------------------------------------
// Real Linux / UDP RFC 1035 DNS CNAME Resolver
// ---------------------------------------------------------------------------

const DNS_TYPE_CNAME: u16 = 5;
const DNS_CLASS_IN: u16 = 1;
const MAX_DNS_POINTER_JUMPS: usize = 16;

static NEXT_DNS_TXID: AtomicU16 = AtomicU16::new(0x4f01);

/// Lightweight pure-Rust RFC 1035 DNS-over-UDP CNAME resolver reading Linux `/etc/resolv.conf`.
#[derive(Clone, Debug)]
pub struct SystemUdpCnameResolver {
    nameservers: Vec<SocketAddr>,
    timeout: Duration,
}

impl SystemUdpCnameResolver {
    /// Construct a resolver using explicit DNS server socket addresses (useful for testing
    /// against a local loopback mock DNS server or pinned resolver).
    pub fn with_nameservers(nameservers: Vec<SocketAddr>, timeout: Duration) -> Self {
        Self {
            nameservers,
            timeout,
        }
    }

    /// Read nameservers from Linux `/etc/resolv.conf` (falling back to empty if missing).
    pub fn from_system_resolv_conf(timeout: Duration) -> Self {
        let content = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        let nameservers = parse_resolv_conf_nameservers(&content);
        Self {
            nameservers,
            timeout,
        }
    }

    pub fn nameservers(&self) -> &[SocketAddr] {
        &self.nameservers
    }
}

impl CnameResolver for SystemUdpCnameResolver {
    fn resolve_cname(&self, hostname: &str) -> Result<Option<CnameRecord>, CnameError> {
        if self.nameservers.is_empty() {
            return Err(CnameError::NoNameserver);
        }

        let txid = NEXT_DNS_TXID.fetch_add(1, Ordering::Relaxed);
        let query = encode_cname_query(txid, hostname)?;

        let mut last_err: Option<CnameError> = None;
        for &server in &self.nameservers {
            let bind_addr = if server.is_ipv6() {
                "[::]:0"
            } else {
                "0.0.0.0:0"
            };
            let socket = match UdpSocket::bind(bind_addr) {
                Ok(s) => s,
                Err(e) => {
                    last_err = Some(CnameError::Io(e));
                    continue;
                }
            };
            let _ = socket.set_read_timeout(Some(self.timeout));
            let _ = socket.set_write_timeout(Some(self.timeout));

            if let Err(e) = socket.send_to(&query, server) {
                last_err = Some(CnameError::Io(e));
                continue;
            }

            let mut buf = [0u8; 1500];
            match socket.recv_from(&mut buf) {
                Ok((len, _)) => return parse_cname_response(txid, hostname, &buf[..len]),
                Err(e) => {
                    last_err = Some(CnameError::Io(e));
                }
            }
        }

        Err(last_err.unwrap_or(CnameError::NoNameserver))
    }
}

/// Parse `nameserver <ip>` lines from `/etc/resolv.conf`.
pub fn parse_resolv_conf_nameservers(content: &str) -> Vec<SocketAddr> {
    let mut servers = Vec::new();
    for line in content.lines() {
        let stripped = line.split(['#', ';']).next().unwrap_or("").trim();
        let mut parts = stripped.split_whitespace();
        if parts.next() == Some("nameserver")
            && let Some(addr_str) = parts.next()
            && let Ok(ip) = addr_str.parse::<IpAddr>()
        {
            servers.push(SocketAddr::new(ip, 53));
        }
    }
    servers
}

/// Encode a standard RFC 1035 DNS query packet for `QTYPE=CNAME`, `QCLASS=IN`, `RD=1`.
pub fn encode_cname_query(txid: u16, hostname: &str) -> Result<Vec<u8>, CnameError> {
    let normalized = normalize_host(hostname);
    if normalized.is_empty() || normalized.len() > 253 {
        return Err(CnameError::InvalidHostname(hostname.to_owned()));
    }

    let mut buf = Vec::with_capacity(64);
    // Header (12 bytes): ID, Flags (RD=1 -> 0x0100), QDCOUNT=1, ANCOUNT=0, NSCOUNT=0, ARCOUNT=0
    buf.extend_from_slice(&txid.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes());

    for label in normalized.split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            return Err(CnameError::InvalidHostname(hostname.to_owned()));
        }
        buf.push(label.len() as u8);
        buf.extend_from_slice(label.as_bytes());
    }
    buf.push(0); // Root label terminator

    buf.extend_from_slice(&DNS_TYPE_CNAME.to_be_bytes());
    buf.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    Ok(buf)
}

/// Parse an RFC 1035 DNS response packet and follow any CNAME chain in the answer section.
pub fn parse_cname_response(
    expected_txid: u16,
    query_host: &str,
    packet: &[u8],
) -> Result<Option<CnameRecord>, CnameError> {
    if packet.len() < 12 {
        return Err(CnameError::ProtocolError(
            "packet shorter than 12 bytes".into(),
        ));
    }

    let txid = u16::from_be_bytes([packet[0], packet[1]]);
    if txid != expected_txid {
        return Err(CnameError::ProtocolError("transaction ID mismatch".into()));
    }
    let flags = u16::from_be_bytes([packet[2], packet[3]]);
    if (flags & 0x8000) == 0 {
        return Err(CnameError::ProtocolError(
            "QR bit indicates query, not response".into(),
        ));
    }
    let rcode = flags & 0x000f;
    if rcode != 0 {
        // NXDOMAIN / SERVFAIL / NOERROR with no CNAME -> treat non-zero RCODE as no CNAME
        return Ok(None);
    }

    let qdcount = u16::from_be_bytes([packet[4], packet[5]]) as usize;
    let ancount = u16::from_be_bytes([packet[6], packet[7]]) as usize;

    let mut offset = 12usize;
    for _ in 0..qdcount {
        let (_, next_offset) = decode_dns_name(packet, offset)?;
        if next_offset + 4 > packet.len() {
            return Err(CnameError::ProtocolError(
                "truncated question section".into(),
            ));
        }
        offset = next_offset + 4; // QTYPE + QCLASS
    }

    let mut cnames: HashMap<String, (String, u32)> = HashMap::new();
    for _ in 0..ancount {
        let (owner, next_offset) = decode_dns_name(packet, offset)?;
        if next_offset + 10 > packet.len() {
            return Err(CnameError::ProtocolError("truncated answer header".into()));
        }
        let rtype = u16::from_be_bytes([packet[next_offset], packet[next_offset + 1]]);
        let rclass = u16::from_be_bytes([packet[next_offset + 2], packet[next_offset + 3]]);
        let ttl = u32::from_be_bytes([
            packet[next_offset + 4],
            packet[next_offset + 5],
            packet[next_offset + 6],
            packet[next_offset + 7],
        ]);
        let rdlength =
            u16::from_be_bytes([packet[next_offset + 8], packet[next_offset + 9]]) as usize;
        let rdata_start = next_offset + 10;
        let rdata_end = rdata_start + rdlength;
        if rdata_end > packet.len() {
            return Err(CnameError::ProtocolError("truncated answer RDATA".into()));
        }

        if rtype == DNS_TYPE_CNAME && rclass == DNS_CLASS_IN {
            let (target, _) = decode_dns_name(packet, rdata_start)?;
            cnames.insert(normalize_host(&owner), (normalize_host(&target), ttl));
        }

        offset = rdata_end;
    }

    // Follow CNAME chain starting from `query_host` (cycle-guarded).
    let mut current = normalize_host(query_host);
    let mut visited = HashSet::new();
    let mut min_ttl: Option<u32> = None;
    let mut final_target: Option<String> = None;

    while let Some((next, ttl)) = cnames.get(&current) {
        if !visited.insert(current.clone()) {
            break;
        }
        min_ttl = Some(min_ttl.map_or(*ttl, |m| m.min(*ttl)));
        final_target = Some(next.clone());
        current = next.clone();
    }

    Ok(final_target.map(|canonical_name| CnameRecord {
        canonical_name,
        ttl: Duration::from_secs(u64::from(min_ttl.unwrap_or(60))),
    }))
}

/// Decode a DNS domain name with RFC 1035 compression pointers, returning `(name, next_offset)`.
fn decode_dns_name(packet: &[u8], start: usize) -> Result<(String, usize), CnameError> {
    let mut labels: Vec<String> = Vec::new();
    let mut cursor = start;
    let mut end_offset: Option<usize> = None;
    let mut jumps = 0usize;

    loop {
        if cursor >= packet.len() {
            return Err(CnameError::ProtocolError(
                "unexpected EOF reading DNS name".into(),
            ));
        }
        let len = packet[cursor];
        if len == 0 {
            if end_offset.is_none() {
                end_offset = Some(cursor + 1);
            }
            break;
        }
        if (len & 0xc0) == 0xc0 {
            // Compression pointer
            if cursor + 1 >= packet.len() {
                return Err(CnameError::ProtocolError(
                    "truncated DNS compression pointer".into(),
                ));
            }
            jumps += 1;
            if jumps > MAX_DNS_POINTER_JUMPS {
                return Err(CnameError::ProtocolError(
                    "DNS compression pointer loop".into(),
                ));
            }
            if end_offset.is_none() {
                end_offset = Some(cursor + 2);
            }
            let ptr = (usize::from(len & 0x3f) << 8) | usize::from(packet[cursor + 1]);
            if ptr >= packet.len() {
                return Err(CnameError::ProtocolError(
                    "DNS compression pointer out of bounds".into(),
                ));
            }
            cursor = ptr;
        } else if (len & 0xc0) == 0 {
            let label_len = usize::from(len);
            let label_start = cursor + 1;
            let label_end = label_start + label_len;
            if label_end > packet.len() {
                return Err(CnameError::ProtocolError("truncated DNS label".into()));
            }
            let label = std::str::from_utf8(&packet[label_start..label_end])
                .map_err(|_| CnameError::ProtocolError("non-UTF8 DNS label".into()))?;
            labels.push(label.to_ascii_lowercase());
            cursor = label_end;
        } else {
            return Err(CnameError::ProtocolError("reserved DNS label type".into()));
        }
    }

    Ok((labels.join("."), end_offset.unwrap_or(cursor)))
}
