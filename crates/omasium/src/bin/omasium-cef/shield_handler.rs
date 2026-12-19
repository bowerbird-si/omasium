//! Live CEF 158 `omasium-shield` integration (`BWB-1662`, `BWB-1663`, `docs/shield.md`).
//!
//! Shares ONE `Arc<omasium_shield::Shield>` (backed by lock-free `ArcSwap<adblock::Engine>`)
//! across every browser view in `omasium-cef` (zero per-tab engine duplication) and wires:
//! - Layer 1 (`OnBeforeBrowse`): URL hygiene (tracking-param stripping, bounce-tracker
//!   debouncing, HTTPS-First upgrade with localhost/LAN exemptions).
//! - Layer 2 (`OnBeforeResourceLoad` / `GetResourceHandler` / `OnResourceResponse`):
//!   lock-free `adblock-rust` blocking (`RV_CANCEL`), in-memory 0 ms `200 OK` `$redirect`
//!   surrogates (`noopjs`, `1x1.gif`, `noop-gtag`, `nooptext`, `noopcss`), and `$csp`
//!   enforcement.
//! - Layer 3 (`CnameUncloaker`): bounded non-blocking IO-thread CNAME cache checks.
//! - Layer 4 (`Page.addScriptToEvaluateOnNewDocument` + `CefResponseFilter`): pre-parse
//!   scriptlets before site `<script>` execution + `/youtubei/v1/player` JSON pruning.
//! - Layer 5 (document-start `<style>` + Element Zapper): zero-flash cosmetic CSS hiding
//!   (`url_cosmetic_resources`), procedural evaluator only when needed, and live
//!   `custom-filters.txt` hot-rebuild + atomic `ArcSwap` swap.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI32, Ordering},
};
use std::time::Duration;

use cef::*;
use omasium_shield::{
    BlockedEntry, CnameCacheConfig, CnameUncloaker, FilterListSource, NetworkDecision, Shield,
    ShieldConfig, ShieldLayer, ShieldMode as NativeShieldMode, SystemUdpCnameResolver,
    is_youtube_player_endpoint, load_filter_sources, normalize_host, now_unix_ms,
    procedural_evaluator_script, prune_youtube_player_json,
};

use super::host_protocol::{
    HelperExtensionEvent, SHIELD_CUSTOM_FILTERS_ENV, SHIELD_EXTRA_RULES_ENV,
    SHIELD_SNAPSHOT_PATH_ENV, ShieldBlockedEntry, ShieldMode as WireShieldMode,
};

/// Maximum buffered response payload size for JSON pruning / CSP meta injection (16 MiB).
const MAX_FILTER_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// Event callback used by `ShieldRuntime` to forward live Shield events onto the IPC socket.
pub type ShieldEmitter = Arc<dyn Fn(HelperExtensionEvent) + Send + Sync>;

#[derive(Default)]
struct ViewDocScriptState {
    active_script_id: Option<String>,
    pending_add_cdp_id: Option<i32>,
    sent_add_cdp_ids: HashSet<i32>,
    latest_url: Option<String>,
    cosmetic_exceptions: HashSet<String>,
    generichide: bool,
}

/// Process-wide Shield runtime shared by all tabs/views in one `omasium-cef` helper.
pub struct ShieldRuntime {
    shield: Arc<Shield>,
    emit: ShieldEmitter,
    view_urls: Mutex<HashMap<u64, String>>,
    pending_hygiene_redirects: Mutex<HashMap<u64, String>>,
    view_doc_scripts: Mutex<HashMap<u64, ViewDocScriptState>>,
    next_cdp_id: AtomicI32,
}

impl ShieldRuntime {
    /// Instantiate ONE shared `Arc<Shield>` for this `omasium-cef` process.
    pub fn from_env(emit: ShieldEmitter) -> Arc<Self> {
        let config = ShieldConfig::default();
        let custom_filters_path = resolve_custom_filters_path();
        let snapshot_path = resolve_snapshot_path();
        let extra_rules_path = env::var_os(SHIELD_EXTRA_RULES_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        let shield = if let Some(extra_path) = extra_rules_path {
            let mut sources = load_filter_sources(None, &config.lists, config.cookie_banners, None)
                .unwrap_or_default();
            if let Ok(text) = fs::read_to_string(&extra_path) {
                sources.push(FilterListSource {
                    id: "extra-rules".to_owned(),
                    title: Some("Extra Shield Rules".to_owned()),
                    text,
                });
            }
            Shield::from_sources(config, sources, custom_filters_path, true)
        } else {
            Shield::from_snapshot_or_compile(
                snapshot_path.as_deref(),
                None,
                custom_filters_path,
                config,
                true,
            )
            .unwrap_or_else(|_| Shield::with_builtin_rules())
        };

        // Attach Layer 3 bounded non-blocking CNAME uncloaker (auto-skips loopback/LAN/2nd-level).
        let uncloaker = Arc::new(CnameUncloaker::new(
            Arc::new(SystemUdpCnameResolver::from_system_resolv_conf(
                Duration::from_millis(500),
            )),
            CnameCacheConfig::default(),
        ));
        shield.set_cname_uncloaker(Some(uncloaker));

        Arc::new(Self {
            shield: Arc::new(shield),
            emit,
            view_urls: Mutex::new(HashMap::new()),
            pending_hygiene_redirects: Mutex::new(HashMap::new()),
            view_doc_scripts: Mutex::new(HashMap::new()),
            next_cdp_id: AtomicI32::new(100_000),
        })
    }

    /// Borrow the single shared `Arc<Shield>`.
    #[allow(dead_code)]
    pub fn shield(&self) -> &Arc<Shield> {
        &self.shield
    }

    /// Attach a per-view CDP observer to track `Page.addScriptToEvaluateOnNewDocument` IDs
    /// and handle incremental generic cosmetic class/ID queries (`__omasiumShieldCosmetic`).
    pub fn attach_cdp_observer(
        self: &Arc<Self>,
        view_id: u64,
        host: &BrowserHost,
    ) -> Option<Registration> {
        let mut observer = ShieldCdpObserver::new(Arc::clone(self), view_id);
        let reg = host.add_dev_tools_message_observer(Some(&mut observer));
        self.send_cdp_fire_and_forget(host, "Page.enable", serde_json::json!({}));
        self.send_cdp_fire_and_forget(host, "Runtime.enable", serde_json::json!({}));
        self.send_cdp_fire_and_forget(
            host,
            "Runtime.addBinding",
            serde_json::json!({ "name": "__omasiumShieldCosmetic" }),
        );
        reg
    }

    /// Register a newly created view's initial URL and install its document-start bundle.
    pub fn register_view(&self, view_id: u64, initial_url: &str, host: Option<&BrowserHost>) {
        self.view_urls
            .lock()
            .unwrap()
            .insert(view_id, initial_url.to_owned());
        self.view_doc_scripts
            .lock()
            .unwrap()
            .entry(view_id)
            .or_default();
        if let Some(host) = host {
            self.install_document_start_for_url(view_id, host, initial_url);
        }
        self.emit_stats(view_id);
    }

    /// Clean up per-view tracking maps when a view closes.
    pub fn unregister_view(&self, view_id: u64) {
        self.view_urls.lock().unwrap().remove(&view_id);
        self.pending_hygiene_redirects
            .lock()
            .unwrap()
            .remove(&view_id);
        self.view_doc_scripts.lock().unwrap().remove(&view_id);
        self.shield.clear_tab_log(&tab_key(view_id));
    }

    /// Return the view's currently tracked main-frame URL (used by IO-thread subresources).
    pub fn current_url_for_view(&self, view_id: u64) -> Option<String> {
        self.view_urls.lock().unwrap().get(&view_id).cloned()
    }

    /// Return all active view IDs currently navigated to `host`.
    pub fn views_matching_host(&self, host: &str) -> Vec<(u64, String)> {
        let target = normalize_host(host);
        if target.is_empty() {
            return Vec::new();
        }
        self.view_urls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, url)| extract_host(url) == target)
            .map(|(&vid, url)| (vid, url.clone()))
            .collect()
    }

    /// Layer 1 (`OnBeforeBrowse`) hook for main-frame HTTP(S) navigations.
    ///
    /// Returns `Some(cleaned_url)` when the caller should cancel the original dirty
    /// request and load `cleaned_url` instead (stripping tracking params, debouncing
    /// bounce trackers, or applying HTTPS-First upgrade outside localhost/LAN).
    pub fn handle_before_browse(
        &self,
        view_id: u64,
        browser: Option<&Browser>,
        url: &str,
        is_main_frame: bool,
    ) -> Option<String> {
        if !is_main_frame {
            return None;
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            self.view_urls
                .lock()
                .unwrap()
                .insert(view_id, url.to_owned());
            if let Some(host) = browser.and_then(|b| b.host()) {
                self.remove_document_start(view_id, &host);
            }
            return None;
        }

        // Check if this browse is the cleaned destination of a Layer 1 redirect we just issued.
        let is_hygiene_followup = {
            let mut pending = self.pending_hygiene_redirects.lock().unwrap();
            if pending
                .get(&view_id)
                .is_some_and(|expected| expected == url)
            {
                pending.remove(&view_id);
                true
            } else {
                pending.remove(&view_id);
                false
            }
        };

        if !is_hygiene_followup {
            // Fresh main-frame navigation: reset this view's blocked log BEFORE any
            // subresources for the new document can race on the IO thread.
            self.shield.clear_tab_log(&tab_key(view_id));
            self.view_urls
                .lock()
                .unwrap()
                .insert(view_id, url.to_owned());

            let cleaned = self.shield.clean_navigation_url(url);
            if cleaned.changed && cleaned.url != url {
                let mut notes = Vec::new();
                if let Some(from) = &cleaned.debounced_from {
                    notes.push(format!("debounce:{from}"));
                }
                if !cleaned.stripped_params.is_empty() {
                    notes.push(format!(
                        "strip_params:{}",
                        cleaned.stripped_params.join(",")
                    ));
                }
                if cleaned.upgraded_to_https {
                    notes.push("https_upgrade".to_owned());
                }
                if notes.is_empty() {
                    notes.push("url_hygiene".to_owned());
                }
                let entry = BlockedEntry {
                    host: extract_host(url),
                    url: url.to_owned(),
                    resource_type: "document".to_owned(),
                    matched_rule: Some(notes.join(";")),
                    layer: ShieldLayer::UrlHygiene,
                    timestamp_ms: now_unix_ms(),
                    cname_target: None,
                };
                self.record_and_emit_block(view_id, entry);
                self.pending_hygiene_redirects
                    .lock()
                    .unwrap()
                    .insert(view_id, cleaned.url.clone());
                self.view_urls
                    .lock()
                    .unwrap()
                    .insert(view_id, cleaned.url.clone());
                if let Some(host) = browser.and_then(|b| b.host()) {
                    self.install_document_start_for_url(view_id, &host, &cleaned.url);
                }
                return Some(cleaned.url);
            }
            self.emit_stats(view_id);
        } else {
            self.view_urls
                .lock()
                .unwrap()
                .insert(view_id, url.to_owned());
        }

        if let Some(host) = browser.and_then(|b| b.host()) {
            self.install_document_start_for_url(view_id, &host, url);
        }
        None
    }

    /// Belt-and-suspenders document-start cosmetic injection on `OnLoadStart` so redirects
    /// or newly committed origins always receive domain cosmetics with zero flash.
    pub fn on_load_start_main_frame(&self, view_id: u64, frame: &Frame, committed_url: &str) {
        self.view_urls
            .lock()
            .unwrap()
            .insert(view_id, committed_url.to_owned());
        if !(committed_url.starts_with("http://") || committed_url.starts_with("https://")) {
            return;
        }
        let cosmetic = self.shield.cosmetic_resources(committed_url);
        if !cosmetic.stylesheet.is_empty() {
            let js = build_cosmetic_css_injector(&cosmetic.stylesheet);
            frame.execute_java_script(
                Some(&js.as_str().into()),
                Some(&"omasium://shield-cosmetic".into()),
                0,
            );
        }
        self.emit_stats(view_id);
    }

    /// Create a per-request `ResourceRequestHandler` for `RequestHandler::resource_request_handler`.
    pub fn create_resource_request_handler(
        self: &Arc<Self>,
        view_id: u64,
        request_url: &str,
        source_url: String,
    ) -> Option<ResourceRequestHandler> {
        if !(request_url.starts_with("http://") || request_url.starts_with("https://")) {
            return None;
        }
        Some(ShieldResourceRequestHandler::new(
            Arc::clone(self),
            view_id,
            source_url,
            Arc::new(Mutex::new(RequestEvalState::default())),
        ))
    }

    /// Live command: `SetHostShieldMode { host, mode }` — updates the shared `Arc<Shield>`
    /// and returns `(view_id, current_url)` pairs that should be reloaded immediately.
    /// Live command: `SetDefaultShieldMode { mode }` (Settings Control Centre / `config.lua`).
    pub fn set_default_mode(
        &self,
        mode: WireShieldMode,
        lookup_host: impl Fn(u64) -> Option<BrowserHost>,
    ) {
        let mut cfg = self.shield.config();
        cfg.mode = from_wire_mode(mode);
        self.shield.set_config(cfg);

        let views: Vec<(u64, String)> = self
            .view_urls
            .lock()
            .unwrap()
            .iter()
            .map(|(&vid, url)| (vid, url.clone()))
            .collect();
        for (vid, url) in views {
            if let Some(browser_host) = lookup_host(vid) {
                self.install_document_start_for_url(vid, &browser_host, &url);
            }
            self.emit_stats(vid);
        }
    }

    pub fn set_host_mode(
        &self,
        host: &str,
        mode: WireShieldMode,
        lookup_host: impl Fn(u64) -> Option<BrowserHost>,
    ) -> Vec<u64> {
        let native_mode = from_wire_mode(mode);
        self.shield.set_host_mode(host, native_mode);

        let matching = self.views_matching_host(host);
        let mut to_reload = Vec::with_capacity(matching.len());
        for (vid, url) in matching {
            if let Some(browser_host) = lookup_host(vid) {
                self.install_document_start_for_url(vid, &browser_host, &url);
            }
            self.emit_stats(vid);
            to_reload.push(vid);
        }
        to_reload
    }

    /// Live command: `AllowShieldHost { host, on_site }`.
    pub fn allow_host_on(&self, blocked_host: &str, on_site: &str) {
        self.shield.allow_host_on(blocked_host, on_site);
        for (vid, _) in self.views_matching_host(on_site) {
            self.emit_stats(vid);
        }
    }

    /// Live command: `ZapSelector { view_id, host, selector }`.
    pub fn zap_selector(
        &self,
        view_id: u64,
        host: &str,
        selector: &str,
        browser: Option<&Browser>,
    ) {
        let Ok(entry) = self.shield.zap_selector(host, selector) else {
            return;
        };
        if let Some(browser) = browser {
            if let Some(frame) = browser.main_frame() {
                let css = format!("{} {{ display: none !important; }}\n", entry.selector);
                let js = build_append_cosmetic_css(&css);
                frame.execute_java_script(
                    Some(&js.as_str().into()),
                    Some(&"omasium://shield-zapper".into()),
                    0,
                );
            }
            if let Some(browser_host) = browser.host()
                && let Some(url) = self.current_url_for_view(view_id)
            {
                self.install_document_start_for_url(view_id, &browser_host, &url);
            }
        }
        (self.emit)(HelperExtensionEvent::ShieldCustomRuleApplied {
            view_id,
            host: entry.host,
            selector: entry.selector,
            filter_rule: entry.filter_rule,
        });
    }

    /// Live command: `UndoZapSelector { view_id }`.
    pub fn undo_last_zap(&self, view_id: u64, browser: Option<&Browser>) {
        if self.shield.undo_last_zap().ok().flatten().is_some()
            && let Some(browser_host) = browser.and_then(|b| b.host())
            && let Some(url) = self.current_url_for_view(view_id)
        {
            self.install_document_start_for_url(view_id, &browser_host, &url);
        }
    }

    /// Live command: `QueryShieldLog { view_id }` -> builds `ShieldLogSnapshot`.
    pub fn build_log_snapshot(&self, view_id: u64) -> HelperExtensionEvent {
        let current_url = self.current_url_for_view(view_id).unwrap_or_default();
        let current_host = extract_host(&current_url);
        let status = self.shield.tab_status(&tab_key(view_id), &current_host);
        HelperExtensionEvent::ShieldLogSnapshot {
            view_id,
            host: status.host,
            mode: to_wire_mode(status.mode),
            blocked_count: status.blocked_count,
            show_lowered_indicator: status.show_lowered_indicator,
            entries: status.recent_blocks.iter().map(to_wire_entry).collect(),
        }
    }

    /// Record a block in `Shield` and emit both `ShieldBlocked` and `ShieldStatsUpdated`.
    pub fn record_and_emit_block(&self, view_id: u64, entry: BlockedEntry) {
        self.shield.record_block(&tab_key(view_id), entry.clone());
        self.emit_existing_block(view_id, &entry);
    }

    /// Emit `ShieldBlocked` + `ShieldStatsUpdated` for an entry already recorded by
    /// `Shield::evaluate_network_request_with_cached_cname`.
    pub fn emit_existing_block(&self, view_id: u64, entry: &BlockedEntry) {
        let current_url = self.current_url_for_view(view_id).unwrap_or_default();
        let current_host = extract_host(&current_url);
        let status = self.shield.tab_status(&tab_key(view_id), &current_host);
        (self.emit)(HelperExtensionEvent::ShieldBlocked {
            view_id,
            entry: to_wire_entry(entry),
            blocked_count: status.blocked_count,
        });
        (self.emit)(HelperExtensionEvent::ShieldStatsUpdated {
            view_id,
            host: status.host,
            mode: to_wire_mode(status.mode),
            blocked_count: status.blocked_count,
            show_lowered_indicator: status.show_lowered_indicator,
        });
    }

    /// Emit the view's current `ShieldStatsUpdated` summary.
    pub fn emit_stats(&self, view_id: u64) {
        let current_url = self.current_url_for_view(view_id).unwrap_or_default();
        let current_host = extract_host(&current_url);
        let status = self.shield.tab_status(&tab_key(view_id), &current_host);
        (self.emit)(HelperExtensionEvent::ShieldStatsUpdated {
            view_id,
            host: status.host,
            mode: to_wire_mode(status.mode),
            blocked_count: status.blocked_count,
            show_lowered_indicator: status.show_lowered_indicator,
        });
    }

    /// Install (or remove when `ShieldMode::Off`) the pre-parse scriptlet + zero-flash
    /// cosmetic CSS document-start bundle via Chromium's in-process CDP
    /// `Page.addScriptToEvaluateOnNewDocument` (runs inside Blink's `DidCreateScriptContext`
    /// BEFORE any page `<script>` executes or paints).
    pub fn install_document_start_for_url(&self, view_id: u64, host: &BrowserHost, url: &str) {
        let cosmetic = self.shield.cosmetic_resources(url);
        let exceptions = cosmetic.exceptions.clone();
        let generichide = cosmetic.generichide;
        let shield_enabled = {
            let host_str = extract_host(url);
            host_str.is_empty() || self.shield.effective_mode_for_host(&host_str).is_enabled()
        };

        let old_id = {
            let mut map = self.view_doc_scripts.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            entry.latest_url = Some(url.to_owned());
            entry.cosmetic_exceptions = exceptions;
            entry.generichide = generichide || !shield_enabled;
            entry.pending_add_cdp_id = None;
            entry.active_script_id.take()
        };
        if let Some(identifier) = old_id {
            self.send_cdp_fire_and_forget(
                host,
                "Page.removeScriptToEvaluateOnNewDocument",
                serde_json::json!({ "identifier": identifier }),
            );
        }

        let Some(source) =
            build_document_start_script(&self.shield, url, &cosmetic, shield_enabled)
        else {
            return;
        };

        let cdp_id = self.next_cdp_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut map = self.view_doc_scripts.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            entry.pending_add_cdp_id = Some(cdp_id);
            entry.sent_add_cdp_ids.insert(cdp_id);
        }
        let payload = serde_json::json!({
            "id": cdp_id,
            "method": "Page.addScriptToEvaluateOnNewDocument",
            "params": {
                "source": source,
            },
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let _ = host.send_dev_tools_message(Some(&bytes));
        }
    }

    fn remove_document_start(&self, view_id: u64, host: &BrowserHost) {
        let old_id = {
            let mut map = self.view_doc_scripts.lock().unwrap();
            let entry = map.entry(view_id).or_default();
            entry.pending_add_cdp_id = None;
            entry.active_script_id.take()
        };
        if let Some(identifier) = old_id {
            self.send_cdp_fire_and_forget(
                host,
                "Page.removeScriptToEvaluateOnNewDocument",
                serde_json::json!({ "identifier": identifier }),
            );
        }
    }

    fn send_cdp_fire_and_forget(
        &self,
        host: &BrowserHost,
        method: &str,
        params: serde_json::Value,
    ) {
        let cdp_id = self.next_cdp_id.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::json!({
            "id": cdp_id,
            "method": method,
            "params": params,
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let _ = host.send_dev_tools_message(Some(&bytes));
        }
    }

    fn handle_cdp_method_result(
        &self,
        view_id: u64,
        browser: Option<&mut Browser>,
        message_id: i32,
        success: bool,
        result_bytes: Option<&[u8]>,
    ) {
        if !success {
            return;
        }
        let Some(identifier) = result_bytes
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
            .and_then(|v| {
                v.get("identifier")
                    .and_then(|s| s.as_str())
                    .map(str::to_owned)
            })
        else {
            return;
        };

        let stale = {
            let mut map = self.view_doc_scripts.lock().unwrap();
            let Some(entry) = map.get_mut(&view_id) else {
                return;
            };
            if !entry.sent_add_cdp_ids.remove(&message_id) {
                return;
            }
            if entry.pending_add_cdp_id == Some(message_id) {
                entry.pending_add_cdp_id = None;
                entry.active_script_id.replace(identifier)
            } else {
                // Superseded by a newer navigation or mode toggle; remove immediately.
                Some(identifier)
            }
        };

        if let Some(stale_id) = stale
            && let Some(host) = browser.and_then(|b| b.host())
        {
            self.send_cdp_fire_and_forget(
                &host,
                "Page.removeScriptToEvaluateOnNewDocument",
                serde_json::json!({ "identifier": stale_id }),
            );
        }
    }

    fn handle_incremental_cosmetic_query(
        &self,
        view_id: u64,
        browser: Option<&mut Browser>,
        payload: &str,
    ) {
        let (url, exceptions, generichide) = {
            let map = self.view_doc_scripts.lock().unwrap();
            let Some(entry) = map.get(&view_id) else {
                return;
            };
            (
                entry.latest_url.clone().unwrap_or_default(),
                entry.cosmetic_exceptions.clone(),
                entry.generichide,
            )
        };
        if generichide || url.is_empty() {
            return;
        }
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(payload) else {
            return;
        };
        let classes: Vec<String> = parsed
            .get("classes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let ids: Vec<String> = parsed
            .get("ids")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if classes.is_empty() && ids.is_empty() {
            return;
        }
        let update = self
            .shield
            .hidden_class_id_selectors(&url, &classes, &ids, &exceptions);
        if update.stylesheet.is_empty() {
            return;
        }
        if let Some(frame) = browser.and_then(|b| b.main_frame()) {
            let js = build_append_generic_cosmetic_css(&update.stylesheet);
            frame.execute_java_script(
                Some(&js.as_str().into()),
                Some(&"omasium://shield-generic-cosmetic".into()),
                0,
            );
        }
    }
}

wrap_dev_tools_message_observer! {
    struct ShieldCdpObserver {
        runtime: Arc<ShieldRuntime>,
        view_id: u64,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            browser: Option<&mut Browser>,
            message_id: i32,
            success: i32,
            result: Option<&[u8]>,
        ) {
            self.runtime.handle_cdp_method_result(
                self.view_id,
                browser,
                message_id,
                success != 0,
                result,
            );
        }

        fn on_dev_tools_event(
            &self,
            browser: Option<&mut Browser>,
            method: Option<&CefString>,
            params: Option<&[u8]>,
        ) {
            let Some(method) = method else {
                return;
            };
            if method.to_string() != "Runtime.bindingCalled" {
                return;
            }
            let Some(bytes) = params else {
                return;
            };
            let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(bytes) else {
                return;
            };
            if parsed.get("name").and_then(|v| v.as_str()) != Some("__omasiumShieldCosmetic") {
                return;
            }
            if let Some(payload) = parsed.get("payload").and_then(|v| v.as_str()) {
                self.runtime
                    .handle_incremental_cosmetic_query(self.view_id, browser, payload);
            }
        }
    }
}

// ============================================================================
// Layer 2 & 4b: CefResourceRequestHandler, Surrogates, $csp & YouTube Pruner
// ============================================================================

#[derive(Default)]
struct RequestEvalState {
    surrogate: Option<(String, Vec<u8>)>,
    csp_header: Option<String>,
}

wrap_resource_request_handler! {
    struct ShieldResourceRequestHandler {
        runtime: Arc<ShieldRuntime>,
        view_id: u64,
        source_url: String,
        state: Arc<Mutex<RequestEvalState>>,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            let Some(request) = request else {
                return ReturnValue::CONTINUE;
            };
            let url = CefString::from(&request.url()).to_string();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return ReturnValue::CONTINUE;
            }
            let rtype = map_cef_resource_type(request.resource_type());
            let method = CefString::from(&request.method())
                .to_string()
                .to_ascii_lowercase();
            let method = if method.is_empty() { "get" } else { method.as_str() };
            let source = if rtype == "document" {
                url.as_str()
            } else {
                self.source_url.as_str()
            };
            let tab = tab_key(self.view_id);

            let eval = self.runtime.shield.evaluate_network_request_with_cached_cname(
                Some(&tab),
                &url,
                source,
                rtype,
                method,
            );

            if let Some(rewritten) = &eval.rewritten_url
                && rewritten != &url
            {
                request.set_url(Some(&rewritten.as_str().into()));
            }

            match eval.decision {
                NetworkDecision::Cancel => {
                    let entry = BlockedEntry {
                        host: extract_host(&url),
                        url,
                        resource_type: rtype.to_owned(),
                        matched_rule: eval.matched_rule,
                        layer: eval.layer.unwrap_or(ShieldLayer::NetworkBlock),
                        timestamp_ms: now_unix_ms(),
                        cname_target: eval.cname_target,
                    };
                    self.runtime.emit_existing_block(self.view_id, &entry);
                    ReturnValue::CANCEL
                }
                NetworkDecision::RedirectSurrogate { mime, body } => {
                    self.state.lock().unwrap().surrogate = Some((mime, body));
                    let entry = BlockedEntry {
                        host: extract_host(&url),
                        url,
                        resource_type: rtype.to_owned(),
                        matched_rule: eval.matched_rule,
                        layer: ShieldLayer::RedirectSurrogate,
                        timestamp_ms: now_unix_ms(),
                        cname_target: None,
                    };
                    self.runtime.emit_existing_block(self.view_id, &entry);
                    ReturnValue::CONTINUE
                }
                NetworkDecision::InjectCsp(csp) => {
                    let entry = BlockedEntry {
                        host: extract_host(&url),
                        url,
                        resource_type: rtype.to_owned(),
                        matched_rule: Some(format!("$csp={csp}")),
                        layer: ShieldLayer::CspInject,
                        timestamp_ms: now_unix_ms(),
                        cname_target: None,
                    };
                    self.state.lock().unwrap().csp_header = Some(csp);
                    self.runtime.emit_existing_block(self.view_id, &entry);
                    ReturnValue::CONTINUE
                }
                NetworkDecision::Allow => ReturnValue::CONTINUE,
            }
        }

        fn resource_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
        ) -> Option<ResourceHandler> {
            let (mime, body) = self.state.lock().unwrap().surrogate.take()?;
            Some(SurrogateResourceHandler::new(
                mime,
                Arc::new(Mutex::new(SurrogateBuffer { body, offset: 0 })),
            ))
        }

        fn on_resource_response(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            response: Option<&mut Response>,
        ) -> i32 {
            // Note: in CEF 158 `response` is read-only here (`cef_resource_request_handler.h`),
            // so `$csp` directives are enforced in `resource_response_filter` via `<meta http-equiv>`
            // injection on HTML documents, while `/youtubei/v1/player` JSON responses are pruned
            // via `YoutubeJsonPruneFilter`.
            let _ = response;
            0
        }

        fn resource_response_filter(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            response: Option<&mut Response>,
        ) -> Option<ResponseFilter> {
            let request = request?;
            let response = response?;
            let url = CefString::from(&request.url()).to_string();
            let status = response.status();
            let mime = CefString::from(&response.mime_type())
                .to_string()
                .to_ascii_lowercase();

            if status == 200
                && should_prune_youtube_player(&self.runtime.shield, &url, &self.source_url, &mime)
            {
                return Some(YoutubeJsonPruneFilter::new(
                    Arc::clone(&self.runtime),
                    self.view_id,
                    url,
                    Arc::new(Mutex::new(BufferedFilterState::default())),
                ));
            }

            if status == 200
                && (mime.contains("html") || mime.is_empty())
                && let Some(csp) = self.state.lock().unwrap().csp_header.take()
            {
                return Some(CspMetaResponseFilter::new(
                    csp,
                    Arc::new(Mutex::new(BufferedFilterState::default())),
                ));
            }

            None
        }
    }
}

struct SurrogateBuffer {
    body: Vec<u8>,
    offset: usize,
}

wrap_resource_handler! {
    struct SurrogateResourceHandler {
        mime: String,
        buffer: Arc<Mutex<SurrogateBuffer>>,
    }

    impl ResourceHandler {
        fn open(
            &self,
            _request: Option<&mut Request>,
            handle_request: Option<&mut i32>,
            _callback: Option<&mut Callback>,
        ) -> i32 {
            if let Some(handle) = handle_request {
                *handle = 1;
            }
            1
        }

        fn response_headers(
            &self,
            response: Option<&mut Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut CefString>,
        ) {
            if let Some(response) = response {
                response.set_status(200);
                response.set_status_text(Some(&"OK".into()));
                response.set_mime_type(Some(&self.mime.as_str().into()));
                if self.mime.starts_with("text/")
                    || self.mime.contains("javascript")
                    || self.mime.contains("json")
                {
                    response.set_charset(Some(&"utf-8".into()));
                }
                response.set_header_by_name(
                    Some(&"Access-Control-Allow-Origin".into()),
                    Some(&"*".into()),
                    1,
                );
                response.set_header_by_name(
                    Some(&"X-Omasium-Shield-Surrogate".into()),
                    Some(&"1".into()),
                    1,
                );
            }
            if let Some(len) = response_length {
                *len = self.buffer.lock().unwrap().body.len() as i64;
            }
        }

        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: i32,
            bytes_read: Option<&mut i32>,
            _callback: Option<&mut ResourceReadCallback>,
        ) -> i32 {
            let Some(bytes_read) = bytes_read else {
                return 0;
            };
            *bytes_read = 0;
            if data_out.is_null() || bytes_to_read <= 0 {
                return 0;
            }
            let mut guard = self.buffer.lock().unwrap();
            let remaining = guard.body.len().saturating_sub(guard.offset);
            if remaining == 0 {
                return 0;
            }
            let count = remaining.min(bytes_to_read as usize);
            // SAFETY: CEF guarantees `data_out` points to at least `bytes_to_read` writable bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    guard.body.as_ptr().add(guard.offset),
                    data_out,
                    count,
                );
            }
            guard.offset += count;
            *bytes_read = count as i32;
            1
        }
    }
}

#[derive(Default)]
struct BufferedFilterState {
    input: Vec<u8>,
    output: Vec<u8>,
    out_offset: usize,
    finalized: bool,
    overflowed: bool,
}

impl BufferedFilterState {
    fn filter_with<F>(
        &mut self,
        data_in: Option<&mut Vec<u8>>,
        mut data_in_read: Option<&mut usize>,
        data_out: Option<&mut Vec<u8>>,
        mut data_out_written: Option<&mut usize>,
        transform: F,
    ) -> ResponseFilterStatus
    where
        F: FnOnce(Vec<u8>) -> Vec<u8>,
    {
        if let Some(read) = data_in_read.as_deref_mut() {
            *read = 0;
        }
        if let Some(written) = data_out_written.as_deref_mut() {
            *written = 0;
        }

        if let Some(inp) = data_in {
            if self.input.len().saturating_add(inp.len()) <= MAX_FILTER_BUFFER_BYTES {
                self.input.extend_from_slice(inp);
            } else {
                self.overflowed = true;
                self.input.extend_from_slice(inp);
            }
            if let Some(read) = data_in_read {
                *read = inp.len();
            }
            return ResponseFilterStatus::NEED_MORE_DATA;
        }

        // EOF signaled by CEF (`data_in == None`): transform once and stream out.
        if !self.finalized {
            self.finalized = true;
            let raw = std::mem::take(&mut self.input);
            self.output = if self.overflowed { raw } else { transform(raw) };
            self.out_offset = 0;
        }

        let remaining = self.output.len().saturating_sub(self.out_offset);
        if remaining == 0 {
            return ResponseFilterStatus::DONE;
        }

        let Some(out) = data_out else {
            return ResponseFilterStatus::DONE;
        };
        let chunk = remaining.min(out.len());
        out[..chunk].copy_from_slice(&self.output[self.out_offset..self.out_offset + chunk]);
        self.out_offset += chunk;
        if let Some(written) = data_out_written {
            *written = chunk;
        }

        if self.out_offset >= self.output.len() {
            ResponseFilterStatus::DONE
        } else {
            ResponseFilterStatus::NEED_MORE_DATA
        }
    }
}

wrap_response_filter! {
    struct YoutubeJsonPruneFilter {
        runtime: Arc<ShieldRuntime>,
        view_id: u64,
        url: String,
        state: Arc<Mutex<BufferedFilterState>>,
    }

    impl ResponseFilter {
        fn init_filter(&self) -> i32 {
            1
        }

        fn filter(
            &self,
            data_in: Option<&mut Vec<u8>>,
            data_in_read: Option<&mut usize>,
            data_out: Option<&mut Vec<u8>>,
            data_out_written: Option<&mut usize>,
        ) -> ResponseFilterStatus {
            let mut guard = self.state.lock().unwrap();
            guard.filter_with(data_in, data_in_read, data_out, data_out_written, |raw| {
                let Ok(text) = std::str::from_utf8(&raw) else {
                    return raw;
                };
                match prune_youtube_player_json(text) {
                    Ok((pruned, stats)) => {
                        if stats.modified {
                            let entry = BlockedEntry {
                                host: extract_host(&self.url),
                                url: self.url.clone(),
                                resource_type: "xmlhttprequest".to_owned(),
                                matched_rule: Some(format!(
                                    "youtube-json-prune:{}",
                                    stats.removed_keys.join(",")
                                )),
                                layer: ShieldLayer::YoutubePrune,
                                timestamp_ms: now_unix_ms(),
                                cname_target: None,
                            };
                            self.runtime.record_and_emit_block(self.view_id, entry);
                        }
                        pruned.into_bytes()
                    }
                    Err(_) => raw,
                }
            })
        }
    }
}

wrap_response_filter! {
    struct CspMetaResponseFilter {
        csp: String,
        state: Arc<Mutex<BufferedFilterState>>,
    }

    impl ResponseFilter {
        fn init_filter(&self) -> i32 {
            1
        }

        fn filter(
            &self,
            data_in: Option<&mut Vec<u8>>,
            data_in_read: Option<&mut usize>,
            data_out: Option<&mut Vec<u8>>,
            data_out_written: Option<&mut usize>,
        ) -> ResponseFilterStatus {
            let mut guard = self.state.lock().unwrap();
            guard.filter_with(data_in, data_in_read, data_out, data_out_written, |raw| {
                let Ok(html) = String::from_utf8(raw.clone()) else {
                    return raw;
                };
                inject_csp_meta_tag(&html, &self.csp).into_bytes()
            })
        }
    }
}

// ============================================================================
// Pure Helpers (document-start scripts, CSP injection, URL & resource mapping)
// ============================================================================

fn tab_key(view_id: u64) -> String {
    format!("view-{view_id}")
}

pub fn from_wire_mode(mode: WireShieldMode) -> NativeShieldMode {
    match mode {
        WireShieldMode::Off => NativeShieldMode::Off,
        WireShieldMode::Standard => NativeShieldMode::Standard,
        WireShieldMode::Strict => NativeShieldMode::Strict,
    }
}

pub fn to_wire_mode(mode: NativeShieldMode) -> WireShieldMode {
    match mode {
        NativeShieldMode::Off => WireShieldMode::Off,
        NativeShieldMode::Standard => WireShieldMode::Standard,
        NativeShieldMode::Strict => WireShieldMode::Strict,
    }
}

fn to_wire_entry(entry: &BlockedEntry) -> ShieldBlockedEntry {
    ShieldBlockedEntry {
        host: entry.host.clone(),
        url: entry.url.clone(),
        resource_type: entry.resource_type.clone(),
        matched_rule: entry.matched_rule.clone(),
        layer: entry.layer.as_str().to_owned(),
        timestamp_ms: entry.timestamp_ms,
        cname_target: entry.cname_target.clone(),
    }
}

pub fn extract_host(raw: &str) -> String {
    if let Some(after_scheme) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
    {
        let authority = after_scheme
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(after_scheme);
        let host_port = authority
            .rsplit_once('@')
            .map(|(_, hp)| hp)
            .unwrap_or(authority);
        return normalize_host(host_port);
    }
    normalize_host(raw)
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn url_path(raw: &str) -> &str {
    let without_scheme = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    let Some(slash) = without_scheme.find('/') else {
        return "/";
    };
    let tail = &without_scheme[slash..];
    tail.split(['?', '#']).next().unwrap_or(tail)
}

fn should_prune_youtube_player(shield: &Shield, url: &str, source_url: &str, mime: &str) -> bool {
    let site_host = extract_host(source_url);
    if !site_host.is_empty() && !shield.effective_mode_for_host(&site_host).is_enabled() {
        return false;
    }
    let req_host = extract_host(url);
    if !req_host.is_empty() && !shield.effective_mode_for_host(&req_host).is_enabled() {
        return false;
    }
    let matches_endpoint = is_youtube_player_endpoint(url)
        || (is_loopback_host(&req_host) && url_path(url).contains("/youtubei/v1/player"));
    if !matches_endpoint {
        return false;
    }
    mime.is_empty() || mime.contains("json") || mime.contains("text/plain")
}

fn map_cef_resource_type(rt: ResourceType) -> &'static str {
    if rt == ResourceType::MAIN_FRAME || rt == ResourceType::NAVIGATION_PRELOAD_MAIN_FRAME {
        "document"
    } else if rt == ResourceType::SUB_FRAME || rt == ResourceType::NAVIGATION_PRELOAD_SUB_FRAME {
        "subdocument"
    } else if rt == ResourceType::STYLESHEET {
        "stylesheet"
    } else if rt == ResourceType::SCRIPT
        || rt == ResourceType::WORKER
        || rt == ResourceType::SHARED_WORKER
        || rt == ResourceType::SERVICE_WORKER
    {
        "script"
    } else if rt == ResourceType::IMAGE || rt == ResourceType::FAVICON {
        "image"
    } else if rt == ResourceType::FONT_RESOURCE {
        "font"
    } else if rt == ResourceType::OBJECT || rt == ResourceType::PLUGIN_RESOURCE {
        "object"
    } else if rt == ResourceType::MEDIA {
        "media"
    } else if rt == ResourceType::XHR {
        "xmlhttprequest"
    } else if rt == ResourceType::PING {
        "ping"
    } else if rt == ResourceType::CSP_REPORT {
        "csp_report"
    } else {
        "other"
    }
}

fn build_document_start_script(
    shield: &Shield,
    url: &str,
    cosmetic: &omasium_shield::CosmeticBundle,
    shield_enabled: bool,
) -> Option<String> {
    if !shield_enabled {
        return None;
    }
    let scriptlets = shield.pre_parse_scriptlets(url);
    let procedural = procedural_evaluator_script(cosmetic);
    let want_incremental_generic = !cosmetic.generichide;

    if !scriptlets.has_scriptlets
        && cosmetic.stylesheet.is_empty()
        && procedural.is_none()
        && !want_incremental_generic
    {
        return None;
    }

    let mut out = String::new();
    if scriptlets.has_scriptlets {
        out.push_str(&scriptlets.js);
        out.push('\n');
    }
    if !cosmetic.stylesheet.is_empty() {
        out.push_str(&build_cosmetic_css_injector(&cosmetic.stylesheet));
        out.push('\n');
    }
    if want_incremental_generic {
        out.push_str(INCREMENTAL_GENERIC_COSMETIC_JS);
        out.push('\n');
    }
    if let Some(proc_js) = procedural {
        out.push_str(&format!(
            "(function(){{\nconst runProc = () => {{\n{proc_js}\n}};\nif (document.readyState === \"loading\") {{\n  document.addEventListener(\"DOMContentLoaded\", runProc, {{ once: true }});\n}} else {{\n  runProc();\n}}\n}})();\n"
        ));
    }
    Some(out)
}

/// Incremental class/ID observer reporting newly added DOM classes and IDs in small
/// deduplicated batches to `Shield::hidden_class_id_selectors` (`docs/shield.md` §2 Layer 5).
const INCREMENTAL_GENERIC_COSMETIC_JS: &str = r#"(function(){
"use strict";
const seenClasses = new Set();
const seenIds = new Set();
let pendingClasses = [];
let pendingIds = [];
let scheduled = false;
const flush = () => {
  scheduled = false;
  if (pendingClasses.length === 0 && pendingIds.length === 0) { return; }
  const payload = JSON.stringify({ classes: pendingClasses, ids: pendingIds });
  pendingClasses = [];
  pendingIds = [];
  try {
    if (typeof window.__omasiumShieldCosmetic === "function") {
      window.__omasiumShieldCosmetic(payload);
    }
  } catch (_) {}
};
const schedule = () => {
  if (!scheduled) {
    scheduled = true;
    queueMicrotask(flush);
  }
};
const inspectNode = (node) => {
  if (!node || node.nodeType !== 1) { return; }
  if (node.id && !seenIds.has(node.id)) {
    seenIds.add(node.id);
    pendingIds.push(node.id);
    schedule();
  }
  const cl = node.classList;
  if (cl && cl.length > 0) {
    for (let i = 0; i < cl.length; i++) {
      const c = cl[i];
      if (c && !seenClasses.has(c)) {
        seenClasses.add(c);
        pendingClasses.push(c);
        schedule();
      }
    }
  }
};
const inspectSubtree = (root) => {
  if (!root) { return; }
  inspectNode(root);
  if (root.querySelectorAll) {
    const all = root.querySelectorAll("[class],[id]");
    for (let i = 0; i < all.length; i++) { inspectNode(all[i]); }
  }
};
if (typeof MutationObserver !== "undefined") {
  const obs = new MutationObserver((records) => {
    for (let i = 0; i < records.length; i++) {
      const added = records[i].addedNodes;
      for (let j = 0; j < added.length; j++) { inspectSubtree(added[j]); }
    }
  });
  obs.observe(document, { childList: true, subtree: true });
}
if (document.readyState === "loading") {
  document.addEventListener("DOMContentLoaded", () => inspectSubtree(document.documentElement), { once: true });
} else {
  inspectSubtree(document.documentElement);
}
})();"#;

fn build_append_generic_cosmetic_css(extra_css: &str) -> String {
    let escaped_css = serde_json::to_string(extra_css)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace("</", "<\\/");
    format!(
        r#"(function(){{
"use strict";
const EXTRA = {escaped_css};
const target = document.head || document.documentElement;
if (!target) {{ return; }}
let style = document.getElementById("omasium-shield-generic");
if (!style) {{
  style = document.createElement("style");
  style.id = "omasium-shield-generic";
  style.setAttribute("data-omasium-shield-generic", "1");
  target.appendChild(style);
}}
if (!(style.textContent || "").includes(EXTRA)) {{
  style.textContent = (style.textContent || "") + EXTRA;
}}
}})();"#
    )
}

fn build_cosmetic_css_injector(stylesheet: &str) -> String {
    let escaped_css = serde_json::to_string(stylesheet)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace("</", "<\\/");
    format!(
        r#"(function(){{
"use strict";
const CSS = {escaped_css};
const applyCss = () => {{
  const target = document.head || document.documentElement;
  if (!target) {{ return false; }}
  let style = document.getElementById("omasium-shield-cosmetic");
  if (!style) {{
    style = document.createElement("style");
    style.id = "omasium-shield-cosmetic";
    style.setAttribute("data-omasium-shield", "1");
    target.appendChild(style);
  }}
  if (style.textContent !== CSS) {{
    style.textContent = CSS;
  }}
  return true;
}};
if (!applyCss() && typeof MutationObserver !== "undefined") {{
  const obs = new MutationObserver(() => {{
    if (applyCss()) {{ obs.disconnect(); }}
  }});
  obs.observe(document, {{ childList: true, subtree: true }});
}}
}})();"#
    )
}

fn build_append_cosmetic_css(extra_css: &str) -> String {
    let escaped_css = serde_json::to_string(extra_css)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace("</", "<\\/");
    format!(
        r#"(function(){{
"use strict";
const EXTRA = {escaped_css};
const target = document.head || document.documentElement;
if (!target) {{ return; }}
let style = document.getElementById("omasium-shield-zapper");
if (!style) {{
  style = document.createElement("style");
  style.id = "omasium-shield-zapper";
  style.setAttribute("data-omasium-shield-zapper", "1");
  target.appendChild(style);
}}
style.textContent = (style.textContent || "") + EXTRA;
}})();"#
    )
}

fn inject_csp_meta_tag(html: &str, csp: &str) -> String {
    let escaped = csp
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let tag = format!(r#"<meta http-equiv="Content-Security-Policy" content="{escaped}">"#);
    let lower = html.to_ascii_lowercase();
    if let Some(head_pos) = lower.find("<head")
        && let Some(close_rel) = lower[head_pos..].find('>')
    {
        let insert_at = head_pos + close_rel + 1;
        let mut out = String::with_capacity(html.len() + tag.len());
        out.push_str(&html[..insert_at]);
        out.push_str(&tag);
        out.push_str(&html[insert_at..]);
        return out;
    }
    format!("{tag}{html}")
}

fn resolve_custom_filters_path() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os(SHIELD_CUSTOM_FILTERS_ENV)
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Some(path.join("omasium/shield/custom-filters.txt"));
        }
    }
    env::var_os("HOME").map(|h| Path::new(&h).join(".config/omasium/shield/custom-filters.txt"))
}

fn resolve_snapshot_path() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os(SHIELD_SNAPSHOT_PATH_ENV)
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }
    if let Some(xdg) = env::var_os("XDG_DATA_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            let candidate = path.join("omasium/shield/engine.dat");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}
