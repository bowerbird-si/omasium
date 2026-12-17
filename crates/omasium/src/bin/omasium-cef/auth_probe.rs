//! Phase 3 Passkeys & Extensions Compatibility Probe (`BWB-1443`, `BWB-1447`, `BWB-1671`).
//!
//! Invoked via `omasium-cef --probe-auth <case> [options]`.
//! Exercises real CEF 158 (Chrome runtime + Alloy OSR and transient Chrome-style
//! browsers) against deterministic local fixtures under `fixtures/auth-probe/`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use cef::*;
use serde::Serialize;
use serde_json::{Value, json};

const EXT_VAULT_SIM_ID: &str = "elgpfapolkelpdjbclojcmcphefljcek";
const EXT_CONFLICT_ID: &str = "gkoleaiakiefjffijmigmpabmbfoheof";
const NATIVE_HOST_NAME: &str = "com.omasium.auth_probe_echo";

const MAIN_VIEW_WIDTH: i32 = 800;
const MAIN_VIEW_HEIGHT: i32 = 600;
const POPUP_VIEW_WIDTH: i32 = 360;
const POPUP_VIEW_HEIGHT: i32 = 240;
// Popup sentinel color: #3b82f6 -> BGRA [0xf6, 0x82, 0x3b, 0xff]
const POPUP_SENTINEL_BGRA: [u8; 4] = [0xf6, 0x82, 0x3b, 0xff];

#[derive(Debug, Clone)]
struct ProbeCli {
    case: String,
    json: bool,
    fixtures_dir: PathBuf,
    profile_dir: Option<PathBuf>,
    phase: String,
    nonce: String,
    nm_placement: String,
    order: String,
    subcase: String,
    abort_ms: u64,
    timeout_ms: i64,
    ozone_platform: Option<String>,
    coexist: bool,
    disable_gpu: bool,
}

impl ProbeCli {
    fn parse() -> Result<Self> {
        let mut args = env::args().skip(2);
        let case = args.next().context(
            "missing probe case (expected one of: host-audit, ext-lifecycle, ext-storage-persist, \
             ext-native-msg-path, passkey-conflict, passkey-native-alloy, passkey-native-chrome, \
             isolation, cdp-load-unpacked)",
        )?;
        let default_fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/auth-probe");
        let mut cli = Self {
            case,
            json: false,
            fixtures_dir: default_fixtures,
            profile_dir: None,
            phase: "write".to_owned(),
            nonce: "omasium-phase3-nonce".to_owned(),
            nm_placement: "root_cache".to_owned(),
            order: "vault-first".to_owned(),
            subcase: "incognito-context".to_owned(),
            abort_ms: 2500,
            timeout_ms: 20_000,
            ozone_platform: None,
            coexist: true,
            disable_gpu: false,
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--json" => cli.json = true,
                "--fixtures-dir" => {
                    cli.fixtures_dir =
                        PathBuf::from(args.next().context("--fixtures-dir requires a path")?);
                }
                "--profile-dir" => {
                    cli.profile_dir = Some(PathBuf::from(
                        args.next().context("--profile-dir requires a path")?,
                    ));
                }
                "--phase" => {
                    cli.phase = args.next().context("--phase requires write|verify")?;
                }
                "--nonce" => {
                    cli.nonce = args.next().context("--nonce requires a value")?;
                }
                "--nm-placement" => {
                    cli.nm_placement = args.next().context(
                        "--nm-placement requires root_cache|profile_cache|xdg_chromium|none",
                    )?;
                }
                "--order" => {
                    cli.order = args
                        .next()
                        .context("--order requires vault-first|conflict-first")?;
                }
                "--subcase" => {
                    cli.subcase = args.next().context(
                        "--subcase requires incognito-context|second-profile-context|agent-worker",
                    )?;
                }
                "--abort-ms" => {
                    cli.abort_ms = args
                        .next()
                        .context("--abort-ms requires milliseconds")?
                        .parse()
                        .context("invalid --abort-ms")?;
                }
                "--timeout-ms" => {
                    cli.timeout_ms = args
                        .next()
                        .context("--timeout-ms requires milliseconds")?
                        .parse()
                        .context("invalid --timeout-ms")?;
                }
                "--ozone-platform" => {
                    cli.ozone_platform =
                        Some(args.next().context("--ozone-platform requires a value")?);
                }
                "--no-coexist" => cli.coexist = false,
                "--disable-gpu" => cli.disable_gpu = true,
                other => bail!("unknown --probe-auth flag: {other}"),
            }
        }
        Ok(cli)
    }
}

pub fn run(runtime_version: &str, main_args: Option<&MainArgs>) -> Result<()> {
    let cli = ProbeCli::parse()?;
    let started = Instant::now();
    let payload = match cli.case.as_str() {
        "host-audit" => run_host_audit(runtime_version),
        "ext-lifecycle" => run_ext_lifecycle(&cli, runtime_version, main_args)?,
        "ext-storage-persist" => run_ext_storage_persist(&cli, runtime_version, main_args)?,
        "ext-native-msg-path" => run_ext_native_msg_path(&cli, runtime_version, main_args)?,
        "passkey-conflict" => run_passkey_conflict(&cli, runtime_version, main_args)?,
        "passkey-native-alloy" => run_passkey_native_alloy(&cli, runtime_version, main_args)?,
        "passkey-native-chrome" => run_passkey_native_chrome(&cli, runtime_version, main_args)?,
        "isolation" => run_isolation(&cli, runtime_version, main_args)?,
        "cdp-load-unpacked" => run_cdp_load_unpacked(&cli, runtime_version, main_args)?,
        other => bail!("unknown --probe-auth case: {other}"),
    };
    let mut output = payload;
    if let Some(obj) = output.as_object_mut() {
        obj.insert(
            "wall_ms".to_owned(),
            json!(started.elapsed().as_millis() as u64),
        );
    }
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&output)?);
    } else {
        println!("{}", serde_json::to_string(&output)?);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Local deterministic HTTP server on localhost (Chromium Secure Context + valid
// WebAuthn Relying Party id "localhost").
// ---------------------------------------------------------------------------

struct LocalFixtureServer {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl LocalFixtureServer {
    fn start(html: Vec<u8>) -> Result<Self> {
        let v4 = TcpListener::bind("127.0.0.1:0").context("bind 127.0.0.1:0")?;
        let port = v4.local_addr()?.port();
        let v6 = TcpListener::bind(format!("[::1]:{port}")).ok();
        let stop = Arc::new(AtomicBool::new(false));
        let body = Arc::new(html);

        spawn_accept_loop(v4, Arc::clone(&body), Arc::clone(&stop));
        if let Some(v6) = v6 {
            spawn_accept_loop(v6, body, Arc::clone(&stop));
        }

        Ok(Self { port, stop })
    }

    fn url(&self, query: &str) -> String {
        format!("http://localhost:{}/passkey-login.html?{query}", self.port)
    }
}

impl Drop for LocalFixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn spawn_accept_loop(listener: TcpListener, body: Arc<Vec<u8>>, stop: Arc<AtomicBool>) {
    thread::spawn(move || {
        for stream in listener.incoming() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(stream) = stream {
                let body = Arc::clone(&body);
                thread::spawn(move || serve_http_once(stream, &body));
            }
        }
    });
}

fn serve_http_once(mut stream: TcpStream, body: &[u8]) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    if n == 0 {
        return;
    }
    let req_line = String::from_utf8_lossy(&buf[..n]);
    let first = req_line.lines().next().unwrap_or("");
    let path = first.split_whitespace().nth(1).unwrap_or("/");
    if path.starts_with("/favicon.ico") {
        let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
        let _ = stream.flush();
        return;
    }
    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// CEF 158 App & BrowserProcessHandler (thread-safe fields only)
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct AppSwitches {
    load_extensions: Vec<PathBuf>,
    disable_extensions: bool,
    ozone_platform: Option<String>,
    disable_gpu: bool,
    extra_switches: Vec<(String, Option<String>)>,
}

#[derive(Clone, Default)]
struct DefaultBrowserLog {
    created_urls: Vec<String>,
    browser_ids: Vec<i32>,
}

wrap_app! {
    struct AuthProbeApp {
        switches: Arc<AppSwitches>,
        default_browsers: Arc<Mutex<DefaultBrowserLog>>,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            let is_browser = process_type
                .map(|s| s.to_string().is_empty())
                .unwrap_or(true);
            if !is_browser {
                return;
            }
            let Some(cl) = command_line else { return };
            if self.switches.disable_extensions {
                cl.append_switch(Some(&"disable-extensions".into()));
            } else if !self.switches.load_extensions.is_empty() {
                let joined = self
                    .switches
                    .load_extensions
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join(",");
                cl.append_switch_with_value(
                    Some(&"load-extension".into()),
                    Some(&joined.as_str().into()),
                );
            }
            let resolved_ozone = self.switches.ozone_platform.clone().or_else(|| {
                let has_wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
                let has_x11 = env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
                (!has_wayland && !has_x11).then(|| "headless".to_owned())
            });
            if let Some(ref platform) = resolved_ozone {
                if platform == "auto" {
                    cl.append_switch_with_value(
                        Some(&"ozone-platform-hint".into()),
                        Some(&"auto".into()),
                    );
                } else {
                    cl.append_switch_with_value(
                        Some(&"ozone-platform".into()),
                        Some(&platform.as_str().into()),
                    );
                }
            }
            if self.switches.disable_gpu {
                cl.append_switch(Some(&"disable-gpu".into()));
                cl.append_switch(Some(&"disable-gpu-compositing".into()));
            }
            for (k, v) in &self.switches.extra_switches {
                match v {
                    Some(val) => cl.append_switch_with_value(
                        Some(&k.as_str().into()),
                        Some(&val.as_str().into()),
                    ),
                    None => cl.append_switch(Some(&k.as_str().into())),
                }
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(AuthProbeBph::new(Arc::clone(&self.default_browsers)))
        }
    }
}

wrap_browser_process_handler! {
    struct AuthProbeBph {
        default_browsers: Arc<Mutex<DefaultBrowserLog>>,
    }

    impl BrowserProcessHandler {
        fn default_client(&self) -> Option<Client> {
            Some(DefaultPopupClient::new(Arc::clone(&self.default_browsers)))
        }
    }
}

wrap_client! {
    struct DefaultPopupClient {
        default_browsers: Arc<Mutex<DefaultBrowserLog>>,
    }

    impl Client {
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(DefaultPopupLifeSpan::new(Arc::clone(&self.default_browsers)))
        }
    }
}

wrap_life_span_handler! {
    struct DefaultPopupLifeSpan {
        default_browsers: Arc<Mutex<DefaultBrowserLog>>,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser else { return };
            let id = browser.identifier();
            let url = browser
                .main_frame()
                .map(|f| CefString::from(&f.url()).to_string())
                .unwrap_or_default();
            if let Ok(mut log) = self.default_browsers.lock() {
                log.browser_ids.push(id);
                log.created_urls.push(url);
            }
            // Close unexpected Chrome-created popups cleanly after creation so
            // they never dangle or block cef::shutdown().
            let _ = post_delayed_task(ThreadId::UI, Some(&mut CloseBrowserTask::new(id)), 400);
        }
    }
}

// ---------------------------------------------------------------------------
// CEF initialization helper & shared probe primitives
// ---------------------------------------------------------------------------

struct CefRuntimeGuard {
    root_dir: PathBuf,
    _owned_temp: Option<tempfile::TempDir>,
    log_path: PathBuf,
    default_browsers: Arc<Mutex<DefaultBrowserLog>>,
}

impl CefRuntimeGuard {
    fn initialize(
        main_args: Option<&MainArgs>,
        switches: AppSwitches,
        persistent_root: Option<&Path>,
    ) -> Result<Self> {
        Self::initialize_with_severity(main_args, switches, persistent_root, LogSeverity::INFO)
    }

    fn initialize_with_severity(
        main_args: Option<&MainArgs>,
        switches: AppSwitches,
        persistent_root: Option<&Path>,
        log_severity: LogSeverity,
    ) -> Result<Self> {
        let exe = env::current_exe()?;
        let dir = exe.parent().context("missing executable directory")?;
        let (root_dir, owned_temp) = if let Some(path) = persistent_root {
            fs::create_dir_all(path)?;
            (fs::canonicalize(path)?, None)
        } else {
            // Short path under /tmp to stay well below Chromium's Unix socket limit.
            let td = tempfile::Builder::new()
                .prefix("om-auth-")
                .tempdir_in("/tmp")?;
            let p = fs::canonicalize(td.path())?;
            (p, Some(td))
        };
        let log_path = root_dir.join("cef.log");
        let default_browsers = Arc::new(Mutex::new(DefaultBrowserLog::default()));
        let mut app = AuthProbeApp::new(Arc::new(switches), Arc::clone(&default_browsers));

        let settings = cef::Settings {
            browser_subprocess_path: exe.to_string_lossy().as_ref().into(),
            resources_dir_path: dir.to_string_lossy().as_ref().into(),
            locales_dir_path: dir.join("locales").to_string_lossy().as_ref().into(),
            root_cache_path: root_dir.to_string_lossy().as_ref().into(),
            cache_path: root_dir.to_string_lossy().as_ref().into(),
            log_file: log_path.to_string_lossy().as_ref().into(),
            log_severity,
            locale: "en-US".into(),
            windowless_rendering_enabled: 1,
            ..Default::default()
        };
        ensure!(
            cef::initialize(main_args, Some(&settings), Some(&mut app), ptr::null_mut()) == 1,
            "CEF initialization failed with exit code {}",
            cef::get_exit_code()
        );
        Ok(Self {
            root_dir,
            _owned_temp: owned_temp,
            log_path,
            default_browsers,
        })
    }

    fn read_cef_log_tail(&self, max_lines: usize) -> Vec<String> {
        let Ok(content) = fs::read_to_string(&self.log_path) else {
            return Vec::new();
        };
        let lines: Vec<String> = content.lines().map(ToOwned::to_owned).collect();
        let start = lines.len().saturating_sub(max_lines);
        lines[start..].to_vec()
    }

    fn read_filtered_cef_log(&self) -> Vec<String> {
        let Ok(content) = fs::read_to_string(&self.log_path) else {
            return Vec::new();
        };
        content
            .lines()
            .filter(|line| {
                let lower = line.to_ascii_lowercase();
                lower.contains("webauthn")
                    || lower.contains("fido")
                    || lower.contains("authenticator")
                    || lower.contains("extension")
                    || lower.contains("native")
                    || lower.contains("wayland")
                    || lower.contains("ozone")
                    || lower.contains("error")
                    || lower.contains("warning")
            })
            .take(40)
            .map(ToOwned::to_owned)
            .collect()
    }

    fn read_webauthn_cef_log(&self) -> Vec<String> {
        let Ok(content) = fs::read_to_string(&self.log_path) else {
            return Vec::new();
        };
        content
            .lines()
            .filter(|line| {
                let lower = line.to_ascii_lowercase();
                (lower.contains("webauthn")
                    || lower.contains("fido")
                    || lower.contains("authenticator")
                    || lower.contains("cable")
                    || lower.contains("bluetooth")
                    || lower.contains("hidraw")
                    || lower.contains("modal_dialog"))
                    && !line.contains("OMASIUM_AUTH_PROBE:")
                    && !line.contains("Gatt services have not been fully resolved")
            })
            .take(80)
            .map(ToOwned::to_owned)
            .collect()
    }

    fn default_browser_events(&self) -> Vec<String> {
        self.default_browsers
            .lock()
            .map(|g| g.created_urls.clone())
            .unwrap_or_default()
    }

    fn shutdown(self) {
        // Ensure any remaining default-client popups had a chance to close; all
        // explicit CEF handles must already have been dropped before calling this.
        cef::shutdown();
        drop(self._owned_temp);
    }
}

fn write_native_messaging_manifest(dir: &Path, echo_host_path: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let manifest_path = dir.join(format!("{NATIVE_HOST_NAME}.json"));
    let canonical_host = fs::canonicalize(echo_host_path)
        .with_context(|| format!("missing native host {}", echo_host_path.display()))?;
    let manifest = json!({
        "name": NATIVE_HOST_NAME,
        "description": "Omasium Phase 3 Native Messaging echo host",
        "path": canonical_host.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": [
            format!("chrome-extension://{EXT_VAULT_SIM_ID}/")
        ]
    });
    fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;
    Ok(manifest_path)
}

fn make_profile_context(cache_dir: &Path) -> Result<RequestContext> {
    fs::create_dir_all(cache_dir)?;
    let canonical = fs::canonicalize(cache_dir)?;
    let settings = RequestContextSettings {
        cache_path: canonical.to_string_lossy().as_ref().into(),
        persist_session_cookies: 1,
        ..Default::default()
    };
    request_context_create_context(Some(&settings), None)
        .context("request_context_create_context failed for persistent profile")
}

fn make_incognito_context() -> Result<RequestContext> {
    let settings = RequestContextSettings {
        cache_path: CefString::default(),
        persist_session_cookies: 0,
        ..Default::default()
    };
    request_context_create_context(Some(&settings), None)
        .context("request_context_create_context failed for incognito profile")
}

fn runtime_style_name(style: RuntimeStyle) -> &'static str {
    if style == RuntimeStyle::CHROME {
        "CHROME"
    } else if style == RuntimeStyle::ALLOY {
        "ALLOY"
    } else if style == RuntimeStyle::DEFAULT {
        "DEFAULT"
    } else {
        "UNKNOWN"
    }
}

fn api_surface_report(runtime_version: &str) -> Value {
    json!({
        "runtime_version": runtime_version,
        "cef_api_version": cef::api_version(),
        "cef_extension_api_removed_in_158": true,
        "missing_legacy_apis": [
            "cef_extension.h / CefExtension",
            "cef_extension_handler.h / CefExtensionHandler",
            "CefRequestContext::LoadExtension",
            "CefRequestContext::DidLoadExtension",
            "CefRequestContext::HasExtension",
            "CefRequestContext::GetExtensions",
            "CefRequestContext::GetExtension"
        ],
        "available_runtime_styles": ["DEFAULT", "CHROME", "ALLOY"],
        "windowless_forces_runtime_style": "ALLOY",
    })
}

// ---------------------------------------------------------------------------
// Generic UI-thread browser tracker + task helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct PopupInterceptEvent {
    popup_id: i32,
    target_url: String,
    user_gesture: bool,
    canceled: bool,
}

#[derive(Debug, Clone, Serialize)]
struct ConsoleEntry {
    tag: String,
    message: String,
    source: String,
    line: i32,
}

#[derive(Default)]
struct BrowserSlot {
    browser_id: Option<i32>,
    runtime_style: Option<String>,
    view_size: (i32, i32),
    load_status: Option<i32>,
    load_error: Option<String>,
    paint_count: u32,
    last_paint_size: Option<[i32; 2]>,
    sample_bgra_0_0: Option<[u8; 4]>,
    sentinel_matched: bool,
    sentinel_bgra: Option<[u8; 4]>,
    probe_results: Vec<Value>,
    titles: Vec<String>,
    console_errors: Vec<ConsoleEntry>,
    on_before_popup: Vec<PopupInterceptEvent>,
    ready_for_gesture: bool,
    attach_cdp_observer: bool,
}

type EventCallback = Box<dyn Fn(&Rc<RefCell<ProbeHub>>, &str, &str)>;

struct ProbeHub {
    slots: BTreeMap<String, BrowserSlot>,
    open_browser_ids: Vec<i32>,
    quitting: bool,
    timed_out: bool,
    cdp_registrations: Vec<Registration>,
    cdp_results: Vec<Value>,
    hyprland_snapshots: Vec<Value>,
    on_event: Option<EventCallback>,
}

impl ProbeHub {
    fn new() -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            slots: BTreeMap::new(),
            open_browser_ids: Vec::new(),
            quitting: false,
            timed_out: false,
            cdp_registrations: Vec::new(),
            cdp_results: Vec::new(),
            hyprland_snapshots: Vec::new(),
            on_event: None,
        }))
    }

    fn ensure_slot(&mut self, tag: &str, view_size: (i32, i32), sentinel: Option<[u8; 4]>) {
        let entry = self.slots.entry(tag.to_owned()).or_default();
        entry.view_size = view_size;
        entry.sentinel_bgra = sentinel;
    }

    fn release_cef_handles(&mut self) {
        self.on_event = None;
        self.cdp_registrations.clear();
    }
}

fn finish_hub(hub: &Rc<RefCell<ProbeHub>>, timed_out: bool) {
    let ids_to_close = {
        let mut h = hub.borrow_mut();
        if timed_out {
            h.timed_out = true;
        }
        if h.quitting {
            return;
        }
        h.quitting = true;
        h.release_cef_handles();
        h.open_browser_ids.clone()
    };
    if ids_to_close.is_empty() {
        let _ = post_task(ThreadId::UI, Some(&mut QuitLoopTask::new()));
        return;
    }
    for id in ids_to_close {
        let _ = post_task(ThreadId::UI, Some(&mut CloseBrowserTask::new(id)));
    }
}

fn notify_hub(hub: &Rc<RefCell<ProbeHub>>, tag: &str, kind: &str) {
    let tag_owned = tag.to_owned();
    let kind_owned = kind.to_owned();
    let _ = post_task(
        ThreadId::UI,
        Some(&mut NotifyHubTask::new(hub.clone(), tag_owned, kind_owned)),
    );
}

wrap_task! {
    struct NotifyHubTask {
        hub: Rc<RefCell<ProbeHub>>,
        tag: String,
        kind: String,
    }
    impl Task {
        fn execute(&self) {
            let cb = self.hub.borrow_mut().on_event.take();
            if let Some(f) = cb {
                f(&self.hub, &self.tag, &self.kind);
                let mut h = self.hub.borrow_mut();
                if h.on_event.is_none() {
                    h.on_event = Some(f);
                }
            }
        }
    }
}

wrap_task! {
    struct CloseBrowserTask { id: i32 }
    impl Task {
        fn execute(&self) {
            if let Some(host) =
                browser_host_get_browser_by_identifier(self.id).and_then(|b| b.host())
            {
                host.close_browser(1);
            }
        }
    }
}

wrap_task! {
    struct QuitLoopTask;
    impl Task {
        fn execute(&self) {
            quit_message_loop();
        }
    }
}

wrap_task! {
    struct DeadlineTask {
        hub: Rc<RefCell<ProbeHub>>,
    }
    impl Task {
        fn execute(&self) {
            finish_hub(&self.hub, true);
        }
    }
}

wrap_task! {
    struct DelayedFinishTask {
        hub: Rc<RefCell<ProbeHub>>,
    }
    impl Task {
        fn execute(&self) {
            finish_hub(&self.hub, false);
        }
    }
}

wrap_task! {
    struct LoadUrlTask {
        browser_id: i32,
        url: String,
    }
    impl Task {
        fn execute(&self) {
            if let Some(frame) =
                browser_host_get_browser_by_identifier(self.browser_id).and_then(|b| b.main_frame())
            {
                frame.load_url(Some(&self.url.as_str().into()));
            }
        }
    }
}

wrap_task! {
    struct SendCdpTask {
        browser_id: i32,
        payload: String,
    }
    impl Task {
        fn execute(&self) {
            if let Some(host) =
                browser_host_get_browser_by_identifier(self.browser_id).and_then(|b| b.host())
            {
                let _ = host.send_dev_tools_message(Some(self.payload.as_bytes()));
            }
        }
    }
}

wrap_client! {
    struct ProbeClient {
        hub: Rc<RefCell<ProbeHub>>,
        tag: String,
        windowless: bool,
    }

    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            if self.windowless {
                Some(ProbeRenderHandler::new(self.hub.clone(), self.tag.clone()))
            } else {
                None
            }
        }
        fn display_handler(&self) -> Option<DisplayHandler> {
            Some(ProbeDisplayHandler::new(self.hub.clone(), self.tag.clone()))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(ProbeLoadHandler::new(self.hub.clone(), self.tag.clone()))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(ProbeLifeSpanHandler::new(self.hub.clone(), self.tag.clone()))
        }
    }
}

wrap_render_handler! {
    struct ProbeRenderHandler {
        hub: Rc<RefCell<ProbeHub>>,
        tag: String,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            let (w, h) = self
                .hub
                .borrow()
                .slots
                .get(&self.tag)
                .map(|s| s.view_size)
                .unwrap_or((MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT));
            if let Some(rect) = rect {
                *rect = Rect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                };
            }
        }

        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            kind: PaintElementType,
            _dirty: Option<&[Rect]>,
            buffer: *const u8,
            width: i32,
            height: i32,
        ) {
            if kind != PaintElementType::VIEW || buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            // SAFETY: CEF guarantees width * height * 4 readable BGRA bytes for
            // the duration of on_paint. Read only the first pixel (0, 0).
            let px = unsafe { buffer.cast::<[u8; 4]>().read() };
            let mut matched_now = false;
            {
                let mut h = self.hub.borrow_mut();
                if let Some(slot) = h.slots.get_mut(&self.tag) {
                    slot.paint_count = slot.paint_count.saturating_add(1);
                    slot.last_paint_size = Some([width, height]);
                    slot.sample_bgra_0_0 = Some(px);
                    if let Some(expected) = slot.sentinel_bgra
                        && !slot.sentinel_matched
                        && px == expected
                    {
                        slot.sentinel_matched = true;
                        matched_now = true;
                    }
                }
            }
            if matched_now {
                notify_hub(&self.hub, &self.tag, "sentinel_painted");
            }
        }
    }
}

wrap_display_handler! {
    struct ProbeDisplayHandler {
        hub: Rc<RefCell<ProbeHub>>,
        tag: String,
    }

    impl DisplayHandler {
        fn on_title_change(&self, _browser: Option<&mut Browser>, title: Option<&CefString>) {
            let Some(title) = title.map(ToString::to_string) else {
                return;
            };
            let mut gesture_ready = false;
            {
                let mut h = self.hub.borrow_mut();
                if let Some(slot) = h.slots.get_mut(&self.tag) {
                    slot.titles.push(title.clone());
                    if title == "omasium:auth:ready_for_gesture" && !slot.ready_for_gesture {
                        slot.ready_for_gesture = true;
                        gesture_ready = true;
                    }
                }
            }
            if gesture_ready {
                notify_hub(&self.hub, &self.tag, "ready_for_gesture");
            }
        }

        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            _level: LogSeverity,
            message: Option<&CefString>,
            source: Option<&CefString>,
            line: i32,
        ) -> i32 {
            let Some(msg) = message.map(ToString::to_string) else {
                return 0;
            };
            let src = source.map(ToString::to_string).unwrap_or_default();
            if let Some(json_str) = msg
                .strip_prefix("OMASIUM_AUTH_PROBE:")
                .or_else(|| msg.strip_prefix("OMASIUM_POPUP_PROBE:"))
            {
                if let Ok(parsed) = serde_json::from_str::<Value>(json_str) {
                    if let Some(slot) = self.hub.borrow_mut().slots.get_mut(&self.tag) {
                        slot.probe_results.push(parsed);
                    }
                    notify_hub(&self.hub, &self.tag, "probe_result");
                }
            } else if let Some(slot) = self.hub.borrow_mut().slots.get_mut(&self.tag)
                && slot.console_errors.len() < 32
            {
                slot.console_errors.push(ConsoleEntry {
                    tag: self.tag.clone(),
                    message: msg,
                    source: src,
                    line,
                });
            }
            0
        }
    }
}

wrap_load_handler! {
    struct ProbeLoadHandler {
        hub: Rc<RefCell<ProbeHub>>,
        tag: String,
    }

    impl LoadHandler {
        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            http_status_code: i32,
        ) {
            if frame.is_some_and(|f| f.is_main() != 0) {
                if let Some(slot) = self.hub.borrow_mut().slots.get_mut(&self.tag) {
                    slot.load_status = Some(http_status_code);
                }
                notify_hub(&self.hub, &self.tag, "load_end");
            }
        }

        fn on_load_error(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            code: Errorcode,
            error_text: Option<&CefString>,
            failed_url: Option<&CefString>,
        ) {
            if code == Errorcode::ABORTED || !frame.is_some_and(|f| f.is_main() != 0) {
                return;
            }
            let text = error_text.map(ToString::to_string).unwrap_or_default();
            let url = failed_url.map(ToString::to_string).unwrap_or_default();
            if let Some(slot) = self.hub.borrow_mut().slots.get_mut(&self.tag) {
                slot.load_error = Some(format!("{code:?} ({text}) on {url}"));
            }
            notify_hub(&self.hub, &self.tag, "load_error");
        }
    }
}

wrap_life_span_handler! {
    struct ProbeLifeSpanHandler {
        hub: Rc<RefCell<ProbeHub>>,
        tag: String,
    }

    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            popup_id: i32,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            user_gesture: i32,
            _popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut i32>,
        ) -> i32 {
            let url = target_url.map(ToString::to_string).unwrap_or_default();
            if let Some(slot) = self.hub.borrow_mut().slots.get_mut(&self.tag) {
                slot.on_before_popup.push(PopupInterceptEvent {
                    popup_id,
                    target_url: url,
                    user_gesture: user_gesture != 0,
                    canceled: true,
                });
            }
            // Cancel raw OS popup so probe stays headless/contained while proving interception.
            1
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser else { return };
            let id = browser.identifier();
            let style = browser
                .host()
                .map(|h| runtime_style_name(h.runtime_style()).to_owned())
                .unwrap_or_else(|| "NONE".to_owned());
            let mut attach_cdp = false;
            {
                let mut h = self.hub.borrow_mut();
                h.open_browser_ids.push(id);
                if let Some(slot) = h.slots.get_mut(&self.tag) {
                    slot.browser_id = Some(id);
                    slot.runtime_style = Some(style);
                    attach_cdp = slot.attach_cdp_observer;
                }
            }
            if attach_cdp && let Some(host) = browser.host() {
                let mut observer = ProbeCdpObserver::new(self.hub.clone(), self.tag.clone());
                if let Some(reg) = host.add_dev_tools_message_observer(Some(&mut observer)) {
                    self.hub.borrow_mut().cdp_registrations.push(reg);
                }
            }
            notify_hub(&self.hub, &self.tag, "created");
        }

        fn on_before_close(&self, browser: Option<&mut Browser>) {
            let id = browser.map(|b| b.identifier());
            let should_quit = {
                let mut h = self.hub.borrow_mut();
                if let Some(id) = id {
                    h.open_browser_ids.retain(|x| *x != id);
                }
                h.quitting && h.open_browser_ids.is_empty()
            };
            if should_quit {
                quit_message_loop();
            }
        }
    }
}

wrap_dev_tools_message_observer! {
    struct ProbeCdpObserver {
        hub: Rc<RefCell<ProbeHub>>,
        tag: String,
    }

    impl DevToolsMessageObserver {
        fn on_dev_tools_method_result(
            &self,
            _browser: Option<&mut Browser>,
            message_id: i32,
            success: i32,
            result: Option<&[u8]>,
        ) {
            let body = result
                .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
                .unwrap_or_else(|| {
                    json!(
                        result
                            .map(|b| String::from_utf8_lossy(b).into_owned())
                            .unwrap_or_default()
                    )
                });
            self.hub.borrow_mut().cdp_results.push(json!({
                "tag": self.tag,
                "message_id": message_id,
                "success": success != 0,
                "body": body,
            }));
            notify_hub(&self.hub, &self.tag, "cdp_result");
        }
    }
}

fn spawn_osr_browser(
    hub: &Rc<RefCell<ProbeHub>>,
    tag: &str,
    url: &str,
    view_size: (i32, i32),
    sentinel: Option<[u8; 4]>,
    context: &mut RequestContext,
) -> Result<()> {
    hub.borrow_mut().ensure_slot(tag, view_size, sentinel);
    let mut client = ProbeClient::new(hub.clone(), tag.to_owned(), true);
    let url_cef = CefString::from(url);
    ensure!(
        browser_host_create_browser(
            Some(&WindowInfo::default().set_as_windowless(0)),
            Some(&mut client),
            Some(&url_cef),
            Some(&BrowserSettings::default()),
            None,
            Some(context),
        ) == 1,
        "failed to queue Alloy OSR browser '{tag}'"
    );
    Ok(())
}

fn spawn_chrome_window_browser(
    hub: &Rc<RefCell<ProbeHub>>,
    tag: &str,
    url: &str,
    context: &mut RequestContext,
) -> Result<()> {
    hub.borrow_mut().ensure_slot(tag, (640, 480), None);
    let mut client = ProbeClient::new(hub.clone(), tag.to_owned(), false);
    let url_cef = CefString::from(url);
    let win_info = WindowInfo {
        window_name: CefString::from("Omasium Phase 3 Chrome-Style Probe"),
        bounds: Rect {
            x: 60,
            y: 60,
            width: 640,
            height: 480,
        },
        windowless_rendering_enabled: 0,
        runtime_style: RuntimeStyle::CHROME,
        ..Default::default()
    };
    ensure!(
        browser_host_create_browser(
            Some(&win_info),
            Some(&mut client),
            Some(&url_cef),
            Some(&BrowserSettings::default()),
            None,
            Some(context),
        ) == 1,
        "browser_host_create_browser failed for Chrome-style browser '{tag}'"
    );
    Ok(())
}

fn arm_deadline(hub: &Rc<RefCell<ProbeHub>>, timeout_ms: i64) {
    let mut task = DeadlineTask::new(hub.clone());
    let _ = post_delayed_task(ThreadId::UI, Some(&mut task), timeout_ms);
}

wrap_task! {
    struct SnapshotHyprlandTask {
        hub: Rc<RefCell<ProbeHub>>,
        label: String,
    }
    impl Task {
        fn execute(&self) {
            let snap = query_hyprland_own_windows(&self.label);
            self.hub.borrow_mut().hyprland_snapshots.push(snap);
        }
    }
}

fn query_hyprland_own_windows(label: &str) -> Value {
    let my_pid = std::process::id() as i64;
    let Ok(out) = Command::new("hyprctl").args(["clients", "-j"]).output() else {
        return json!({ "label": label, "available": false });
    };
    if !out.status.success() {
        return json!({ "label": label, "available": false });
    }
    let Ok(clients) = serde_json::from_slice::<Value>(&out.stdout) else {
        return json!({ "label": label, "available": false });
    };
    let own: Vec<Value> = clients
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c.get("pid").and_then(Value::as_i64) == Some(my_pid))
        .map(|c| {
            json!({
                "pid": c.get("pid"),
                "title": c.get("title"),
                "initialTitle": c.get("initialTitle"),
                "class": c.get("class"),
                "initialClass": c.get("initialClass"),
                "mapped": c.get("mapped"),
                "hidden": c.get("hidden"),
                "floating": c.get("floating"),
                "xwayland": c.get("xwayland"),
                "size": c.get("size"),
                "at": c.get("at"),
            })
        })
        .collect();
    json!({
        "label": label,
        "available": true,
        "own_pid": my_pid,
        "window_count": own.len(),
        "windows": own,
    })
}

fn send_cdp_click_with_gesture(browser_id: i32, button_id: &str, cdp_id: i32) {
    let payload = json!({
        "id": cdp_id,
        "method": "Runtime.evaluate",
        "params": {
            "expression": format!("(() => {{ const el = document.getElementById({button_id:?}); if (el) {{ el.click(); return 'clicked'; }} return 'missing'; }})()"),
            "userGesture": true,
            "returnByValue": true
        }
    })
    .to_string();
    let _ = post_task(
        ThreadId::UI,
        Some(&mut SendCdpTask::new(browser_id, payload)),
    );
}

// ---------------------------------------------------------------------------
// Case 1: ext-lifecycle
// ---------------------------------------------------------------------------

struct ExtLifecycleOutcome {
    timed_out: bool,
    main_style: Option<String>,
    popup_style: Option<String>,
    ext_passkey_res: Option<Value>,
    native_msg_res: Option<Value>,
    open_popup_res: Option<Value>,
    popup_probe_res: Option<Value>,
    popup_load_status: Option<i32>,
    popup_load_error: Option<String>,
    popup_paints: u32,
    popup_extent: Option<[i32; 2]>,
    popup_sentinel: bool,
    popup_pixel: Option<[u8; 4]>,
    on_before_popup: Vec<PopupInterceptEvent>,
    main_console: Vec<ConsoleEntry>,
    popup_console: Vec<ConsoleEntry>,
}

fn run_ext_lifecycle(
    cli: &ProbeCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let html = fs::read(cli.fixtures_dir.join("passkey-login.html"))?;
    let ext_dir = fs::canonicalize(cli.fixtures_dir.join("ext-vault-sim"))?;
    let echo_host = cli.fixtures_dir.join("native-host/echo_host.py");
    let server = LocalFixtureServer::start(html)?;

    let guard = CefRuntimeGuard::initialize(
        main_args,
        AppSwitches {
            load_extensions: vec![ext_dir.clone()],
            disable_gpu: cli.disable_gpu,
            ..Default::default()
        },
        cli.profile_dir.as_deref(),
    )?;

    let nm_manifest =
        write_native_messaging_manifest(&guard.root_dir.join("NativeMessagingHosts"), &echo_host)?;

    let outcome = {
        let mut ctx = make_profile_context(&guard.root_dir.join("profile-main"))?;
        let ctx_for_cb = ctx.clone();
        let hub = ProbeHub::new();
        let stage = Rc::new(RefCell::new(0u32));
        let url_native = server.url(&format!("mode=native_msg&nonce={}", cli.nonce));
        let url_open_popup = server.url("mode=open_ext_popup");
        let popup_url = format!(
            "chrome-extension://{EXT_VAULT_SIM_ID}/popup.html?native=1&nonce={}",
            cli.nonce
        );

        let stage_cb = stage.clone();
        hub.borrow_mut().on_event = Some(Box::new(move |hub_rc, tag, kind| {
            let cur = *stage_cb.borrow();
            if tag == "main" && kind == "probe_result" {
                let main_id = hub_rc.borrow().slots.get("main").and_then(|s| s.browser_id);
                if cur == 0 {
                    *stage_cb.borrow_mut() = 1;
                    if let Some(id) = main_id {
                        let _ = post_task(
                            ThreadId::UI,
                            Some(&mut LoadUrlTask::new(id, url_native.clone())),
                        );
                    }
                } else if cur == 1 {
                    *stage_cb.borrow_mut() = 2;
                    let mut ctx_clone = ctx_for_cb.clone();
                    if let Err(err) = spawn_osr_browser(
                        hub_rc,
                        "popup",
                        &popup_url,
                        (POPUP_VIEW_WIDTH, POPUP_VIEW_HEIGHT),
                        Some(POPUP_SENTINEL_BGRA),
                        &mut ctx_clone,
                    ) {
                        if let Some(slot) = hub_rc.borrow_mut().slots.get_mut("popup") {
                            slot.load_error = Some(err.to_string());
                        }
                        finish_hub(hub_rc, false);
                    }
                } else if cur == 3 {
                    *stage_cb.borrow_mut() = 4;
                    let _ = post_delayed_task(
                        ThreadId::UI,
                        Some(&mut DelayedFinishTask::new(hub_rc.clone())),
                        600,
                    );
                }
            } else if tag == "popup" && cur == 2 {
                let popup_ready = {
                    let h = hub_rc.borrow();
                    h.slots.get("popup").is_some_and(|s| {
                        (!s.probe_results.is_empty() && s.sentinel_matched)
                            || s.load_error.is_some()
                    })
                };
                if popup_ready {
                    *stage_cb.borrow_mut() = 3;
                    let main_id = hub_rc.borrow().slots.get("main").and_then(|s| s.browser_id);
                    if let Some(id) = main_id {
                        let _ = post_task(
                            ThreadId::UI,
                            Some(&mut LoadUrlTask::new(id, url_open_popup.clone())),
                        );
                    }
                } else if kind == "probe_result" {
                    // Force repaint so sentinel pixel is delivered promptly.
                    let popup_id = hub_rc
                        .borrow()
                        .slots
                        .get("popup")
                        .and_then(|s| s.browser_id);
                    if let Some(host) = popup_id
                        .and_then(browser_host_get_browser_by_identifier)
                        .and_then(|b| b.host())
                    {
                        host.invalidate(PaintElementType::VIEW);
                    }
                }
            }
        }));

        spawn_osr_browser(
            &hub,
            "main",
            &server.url("mode=ext_passkey"),
            (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
            None,
            &mut ctx,
        )?;
        arm_deadline(&hub, cli.timeout_ms);
        run_message_loop();

        hub.borrow_mut().release_cef_handles();
        let h = hub.borrow();
        let main = h.slots.get("main");
        let popup = h.slots.get("popup");
        ExtLifecycleOutcome {
            timed_out: h.timed_out,
            main_style: main.and_then(|s| s.runtime_style.clone()),
            popup_style: popup.and_then(|s| s.runtime_style.clone()),
            ext_passkey_res: main.and_then(|s| s.probe_results.first().cloned()),
            native_msg_res: main.and_then(|s| s.probe_results.get(1).cloned()),
            open_popup_res: main.and_then(|s| s.probe_results.get(2).cloned()),
            popup_probe_res: popup.and_then(|s| s.probe_results.first().cloned()),
            popup_load_status: popup.and_then(|s| s.load_status),
            popup_load_error: popup.and_then(|s| s.load_error.clone()),
            popup_paints: popup.map(|s| s.paint_count).unwrap_or(0),
            popup_extent: popup.and_then(|s| s.last_paint_size),
            popup_sentinel: popup.map(|s| s.sentinel_matched).unwrap_or(false),
            popup_pixel: popup.and_then(|s| s.sample_bgra_0_0),
            on_before_popup: main.map(|s| s.on_before_popup.clone()).unwrap_or_default(),
            main_console: main.map(|s| s.console_errors.clone()).unwrap_or_default(),
            popup_console: popup.map(|s| s.console_errors.clone()).unwrap_or_default(),
        }
    };

    let default_popups = guard.default_browser_events();
    let cef_log_notes = guard.read_filtered_cef_log();
    guard.shutdown();

    let ext_passkey_ok = outcome
        .ext_passkey_res
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let native_msg_ok = outcome
        .native_msg_res
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let popup_js_ok = outcome
        .popup_probe_res
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let ok = !outcome.timed_out
        && ext_passkey_ok
        && native_msg_ok
        && popup_js_ok
        && outcome.popup_sentinel;

    Ok(json!({
        "case": "ext-lifecycle",
        "ok": ok,
        "timed_out": outcome.timed_out,
        "api_surface": api_surface_report(runtime_version),
        "extension_id": EXT_VAULT_SIM_ID,
        "extension_dir": ext_dir.to_string_lossy(),
        "native_messaging_manifest": nm_manifest.to_string_lossy(),
        "main_browser_runtime_style": outcome.main_style,
        "step_a_ext_passkey_and_autofill": outcome.ext_passkey_res,
        "step_b_native_messaging": outcome.native_msg_res,
        "step_c_secondary_osr_popup": {
            "url": format!("chrome-extension://{EXT_VAULT_SIM_ID}/popup.html"),
            "runtime_style": outcome.popup_style,
            "load_http_status": outcome.popup_load_status,
            "load_error": outcome.popup_load_error,
            "paint_count": outcome.popup_paints,
            "painted_extent": outcome.popup_extent,
            "sentinel_blue_matched": outcome.popup_sentinel,
            "sample_bgra_0_0": outcome.popup_pixel,
            "probe_result": outcome.popup_probe_res,
            "console_messages": outcome.popup_console,
        },
        "step_d_programmatic_popups": {
            "page_result": outcome.open_popup_res,
            "on_before_popup_events": outcome.on_before_popup,
            "default_client_browser_creations": default_popups,
        },
        "main_console_messages": outcome.main_console,
        "cef_log_notes": cef_log_notes,
    }))
}

// ---------------------------------------------------------------------------
// Case 2: ext-storage-persist (write or verify across helper restart)
// ---------------------------------------------------------------------------

fn run_ext_storage_persist(
    cli: &ProbeCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let profile_root = cli
        .profile_dir
        .as_deref()
        .context("ext-storage-persist requires --profile-dir <path>")?;
    let html = fs::read(cli.fixtures_dir.join("passkey-login.html"))?;
    let ext_dir = fs::canonicalize(cli.fixtures_dir.join("ext-vault-sim"))?;
    let server = LocalFixtureServer::start(html)?;

    let mode = match cli.phase.as_str() {
        "write" => "storage_write",
        "verify" => "storage_read",
        other => bail!("invalid --phase {other:?} (expected write|verify)"),
    };

    let guard = CefRuntimeGuard::initialize(
        main_args,
        AppSwitches {
            load_extensions: vec![ext_dir],
            disable_gpu: cli.disable_gpu,
            ..Default::default()
        },
        Some(profile_root),
    )?;

    let (timed_out, result, console) = {
        let mut ctx = make_profile_context(&guard.root_dir.join("profile-main"))?;
        let hub = ProbeHub::new();
        let flush_delay = if cli.phase == "write" { 500 } else { 150 };
        hub.borrow_mut().on_event = Some(Box::new(move |hub_rc, tag, kind| {
            if tag == "main" && kind == "probe_result" {
                // Allow Chromium's extension LevelDB storage backend to flush to disk.
                let _ = post_delayed_task(
                    ThreadId::UI,
                    Some(&mut DelayedFinishTask::new(hub_rc.clone())),
                    flush_delay,
                );
            }
        }));
        let url = server.url(&format!("mode={mode}&nonce={}", cli.nonce));
        spawn_osr_browser(
            &hub,
            "main",
            &url,
            (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
            None,
            &mut ctx,
        )?;
        arm_deadline(&hub, cli.timeout_ms);
        run_message_loop();

        hub.borrow_mut().release_cef_handles();
        let h = hub.borrow();
        let main = h.slots.get("main");
        (
            h.timed_out,
            main.and_then(|s| s.probe_results.first().cloned()),
            main.map(|s| s.console_errors.clone()).unwrap_or_default(),
        )
    };

    guard.shutdown();

    let ok = !timed_out
        && result
            .as_ref()
            .and_then(|v| v.get("ok"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

    Ok(json!({
        "case": "ext-storage-persist",
        "phase": cli.phase,
        "nonce": cli.nonce,
        "profile_dir": profile_root.to_string_lossy(),
        "runtime_version": runtime_version,
        "ok": ok,
        "timed_out": timed_out,
        "result": result,
        "console_messages": console,
    }))
}

// ---------------------------------------------------------------------------
// Case 3: ext-native-msg-path (empirical Linux NativeMessagingHosts discovery)
// ---------------------------------------------------------------------------

fn run_ext_native_msg_path(
    cli: &ProbeCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let html = fs::read(cli.fixtures_dir.join("passkey-login.html"))?;
    let ext_dir = fs::canonicalize(cli.fixtures_dir.join("ext-vault-sim"))?;
    let echo_host = cli.fixtures_dir.join("native-host/echo_host.py");
    let server = LocalFixtureServer::start(html)?;

    let guard = CefRuntimeGuard::initialize(
        main_args,
        AppSwitches {
            load_extensions: vec![ext_dir],
            disable_gpu: cli.disable_gpu,
            ..Default::default()
        },
        cli.profile_dir.as_deref(),
    )?;

    let placed_manifest: Option<PathBuf> = match cli.nm_placement.as_str() {
        "root_cache" => Some(write_native_messaging_manifest(
            &guard.root_dir.join("NativeMessagingHosts"),
            &echo_host,
        )?),
        "profile_cache" => Some(write_native_messaging_manifest(
            &guard.root_dir.join("profile-main/NativeMessagingHosts"),
            &echo_host,
        )?),
        "xdg_chromium" => {
            let xdg = env::var("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|_| env::var("HOME").map(|h| PathBuf::from(h).join(".config")))
                .context("cannot resolve XDG_CONFIG_HOME/HOME")?;
            // Safety guard: only write into XDG_CONFIG_HOME when isolated under /tmp!
            ensure!(
                xdg.starts_with("/tmp"),
                "refusing to write into non-isolated XDG_CONFIG_HOME ({}); set XDG_CONFIG_HOME under /tmp",
                xdg.display()
            );
            Some(write_native_messaging_manifest(
                &xdg.join("chromium/NativeMessagingHosts"),
                &echo_host,
            )?)
        }
        "none" => None,
        other => bail!("invalid --nm-placement: {other}"),
    };

    let (timed_out, result) = {
        let mut ctx = make_profile_context(&guard.root_dir.join("profile-main"))?;
        let hub = ProbeHub::new();
        hub.borrow_mut().on_event = Some(Box::new(|hub_rc, tag, kind| {
            if tag == "main" && kind == "probe_result" {
                finish_hub(hub_rc, false);
            }
        }));
        let url = server.url(&format!("mode=native_msg&nonce={}", cli.nonce));
        spawn_osr_browser(
            &hub,
            "main",
            &url,
            (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
            None,
            &mut ctx,
        )?;
        arm_deadline(&hub, cli.timeout_ms);
        run_message_loop();

        hub.borrow_mut().release_cef_handles();
        let h = hub.borrow();
        (
            h.timed_out,
            h.slots
                .get("main")
                .and_then(|s| s.probe_results.first().cloned()),
        )
    };

    guard.shutdown();

    let connected = result
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(json!({
        "case": "ext-native-msg-path",
        "placement": cli.nm_placement,
        "placed_manifest": placed_manifest.map(|p| p.to_string_lossy().into_owned()),
        "xdg_config_home": env::var("XDG_CONFIG_HOME").ok(),
        "runtime_version": runtime_version,
        "connected": connected,
        "timed_out": timed_out,
        "result": result,
    }))
}

// ---------------------------------------------------------------------------
// Case 4: passkey-conflict (dual-extension world:MAIN race + manifest detector)
// ---------------------------------------------------------------------------

fn detect_main_world_passkey_extensions(ext_dirs: &[PathBuf]) -> Vec<Value> {
    let mut detected = Vec::new();
    for dir in ext_dirs {
        let manifest_path = dir.join("manifest.json");
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let name = manifest
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let main_world_scripts: Vec<String> = manifest
            .get("content_scripts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|cs| cs.get("world").and_then(Value::as_str) == Some("MAIN"))
            .flat_map(|cs| {
                cs.get("js")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s.as_str().map(ToOwned::to_owned))
            })
            .collect();
        let touches_webauthn = main_world_scripts.iter().any(|script| {
            fs::read_to_string(dir.join(script))
                .map(|src| src.contains("navigator.credentials"))
                .unwrap_or(false)
        });
        if !main_world_scripts.is_empty() {
            detected.push(json!({
                "dir": dir.to_string_lossy(),
                "name": name,
                "main_world_scripts": main_world_scripts,
                "references_navigator_credentials": touches_webauthn,
            }));
        }
    }
    detected
}

fn run_passkey_conflict(
    cli: &ProbeCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let html = fs::read(cli.fixtures_dir.join("passkey-login.html"))?;
    let vault_dir = fs::canonicalize(cli.fixtures_dir.join("ext-vault-sim"))?;
    let conflict_dir = fs::canonicalize(cli.fixtures_dir.join("ext-passkey-conflict"))?;
    let load_order = match cli.order.as_str() {
        "vault-first" => vec![vault_dir, conflict_dir],
        "conflict-first" => vec![conflict_dir, vault_dir],
        other => bail!("invalid --order {other:?} (expected vault-first|conflict-first)"),
    };
    let detected = detect_main_world_passkey_extensions(&load_order);
    let server = LocalFixtureServer::start(html)?;

    let guard = CefRuntimeGuard::initialize(
        main_args,
        AppSwitches {
            load_extensions: load_order.clone(),
            disable_gpu: cli.disable_gpu,
            ..Default::default()
        },
        None,
    )?;

    let (timed_out, result) = {
        let mut ctx = make_profile_context(&guard.root_dir.join("profile-main"))?;
        let hub = ProbeHub::new();
        hub.borrow_mut().on_event = Some(Box::new(|hub_rc, tag, kind| {
            if tag == "main" && kind == "probe_result" {
                finish_hub(hub_rc, false);
            }
        }));
        spawn_osr_browser(
            &hub,
            "main",
            &server.url("mode=conflict"),
            (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
            None,
            &mut ctx,
        )?;
        arm_deadline(&hub, cli.timeout_ms);
        run_message_loop();

        hub.borrow_mut().release_cef_handles();
        let h = hub.borrow();
        (
            h.timed_out,
            h.slots
                .get("main")
                .and_then(|s| s.probe_results.first().cloned()),
        )
    };

    guard.shutdown();

    let hook_race_observed = result
        .as_ref()
        .and_then(|v| v.get("ok"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(json!({
        "case": "passkey-conflict",
        "order": cli.order,
        "runtime_version": runtime_version,
        "extension_ids": [EXT_VAULT_SIM_ID, EXT_CONFLICT_ID],
        "load_order": load_order.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "static_conflict_detector": {
            "conflict_warning_triggered": detected.iter().filter(|d| d["references_navigator_credentials"] == true).count() > 1,
            "detected_providers": detected,
        },
        "hook_race_observed": hook_race_observed,
        "timed_out": timed_out,
        "result": result,
    }))
}

// ---------------------------------------------------------------------------
// Case 5: passkey-native-alloy (Path 2 baseline in Alloy OSR)
// ---------------------------------------------------------------------------

fn run_passkey_native_alloy(
    cli: &ProbeCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let html = fs::read(cli.fixtures_dir.join("passkey-login.html"))?;
    let server = LocalFixtureServer::start(html)?;

    let guard = CefRuntimeGuard::initialize_with_severity(
        main_args,
        AppSwitches {
            disable_extensions: true,
            ozone_platform: cli.ozone_platform.clone(),
            disable_gpu: cli.disable_gpu,
            extra_switches: vec![(
                "vmodule".to_owned(),
                Some("*webauthn*=2,*fido*=2,*authenticator*=2,*cable*=2,*bluetooth*=1".to_owned()),
            )],
            ..Default::default()
        },
        None,
        LogSeverity::VERBOSE,
    )?;

    let (timed_out, style, create_res, get_res, console, hyprland_snapshots) = {
        let mut ctx = make_profile_context(&guard.root_dir.join("profile-main"))?;
        let hub = ProbeHub::new();
        let phase = Rc::new(RefCell::new(0u32));
        let url_get = server.url(&format!("mode=native_get&abort_ms={}", cli.abort_ms));

        let phase_cb = phase.clone();
        hub.borrow_mut().on_event = Some(Box::new(move |hub_rc, tag, kind| {
            if tag != "main" {
                return;
            }
            let cur = *phase_cb.borrow();
            let main_id = hub_rc.borrow().slots.get("main").and_then(|s| s.browser_id);
            if kind == "ready_for_gesture" {
                if let Some(id) = main_id {
                    let btn = if cur == 0 { "btn-create" } else { "btn-get" };
                    let label = if cur == 0 {
                        "alloy_during_create"
                    } else {
                        "alloy_during_get"
                    };
                    send_cdp_click_with_gesture(id, btn, if cur == 0 { 101 } else { 102 });
                    let _ = post_delayed_task(
                        ThreadId::UI,
                        Some(&mut SnapshotHyprlandTask::new(
                            hub_rc.clone(),
                            label.to_owned(),
                        )),
                        1200,
                    );
                }
            } else if kind == "probe_result" {
                if cur == 0 {
                    *phase_cb.borrow_mut() = 1;
                    if let Some(slot) = hub_rc.borrow_mut().slots.get_mut("main") {
                        slot.ready_for_gesture = false;
                    }
                    if let Some(id) = main_id {
                        let _ = post_task(
                            ThreadId::UI,
                            Some(&mut LoadUrlTask::new(id, url_get.clone())),
                        );
                    }
                } else {
                    finish_hub(hub_rc, false);
                }
            }
        }));

        spawn_osr_browser(
            &hub,
            "main",
            &server.url(&format!("mode=native_create&abort_ms={}", cli.abort_ms)),
            (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
            None,
            &mut ctx,
        )?;
        arm_deadline(&hub, cli.timeout_ms);
        run_message_loop();

        hub.borrow_mut().release_cef_handles();
        let h = hub.borrow();
        let main = h.slots.get("main");
        (
            h.timed_out,
            main.and_then(|s| s.runtime_style.clone()),
            main.and_then(|s| s.probe_results.first().cloned()),
            main.and_then(|s| s.probe_results.get(1).cloned()),
            main.map(|s| s.console_errors.clone()).unwrap_or_default(),
            h.hyprland_snapshots.clone(),
        )
    };

    let webauthn_log = guard.read_webauthn_cef_log();
    let cef_log_notes = guard.read_filtered_cef_log();
    guard.shutdown();

    Ok(json!({
        "case": "passkey-native-alloy",
        "runtime_version": runtime_version,
        "wayland_display": env::var("WAYLAND_DISPLAY").ok(),
        "display": env::var("DISPLAY").ok(),
        "browser_runtime_style": style,
        "abort_ms": cli.abort_ms,
        "timed_out": timed_out,
        "native_create": create_res,
        "native_get": get_res,
        "hyprland_own_windows": hyprland_snapshots,
        "webauthn_cef_log": webauthn_log,
        "console_messages": console,
        "cef_log_notes": cef_log_notes,
    }))
}

// ---------------------------------------------------------------------------
// Case 6: passkey-native-chrome (Path 2 transient CEF_RUNTIME_STYLE_CHROME)
// ---------------------------------------------------------------------------

struct ChromeNativeOutcome {
    timed_out: bool,
    osr_style: Option<String>,
    osr_paints: u32,
    chrome_created: bool,
    chrome_style: Option<String>,
    chrome_load_error: Option<String>,
    chrome_create_res: Option<Value>,
    chrome_console: Vec<ConsoleEntry>,
    hyprland_snapshots: Vec<Value>,
}

fn run_passkey_native_chrome(
    cli: &ProbeCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let html = fs::read(cli.fixtures_dir.join("passkey-login.html"))?;
    let server = LocalFixtureServer::start(html)?;

    let guard = CefRuntimeGuard::initialize_with_severity(
        main_args,
        AppSwitches {
            disable_extensions: true,
            ozone_platform: cli.ozone_platform.clone(),
            disable_gpu: cli.disable_gpu,
            extra_switches: vec![(
                "vmodule".to_owned(),
                Some("*webauthn*=2,*fido*=2,*authenticator*=2,*cable*=2,*bluetooth*=1".to_owned()),
            )],
            ..Default::default()
        },
        None,
        LogSeverity::VERBOSE,
    )?;

    let outcome = {
        let mut ctx = make_profile_context(&guard.root_dir.join("profile-main"))?;
        let hub = ProbeHub::new();

        hub.borrow_mut().on_event = Some(Box::new(|hub_rc, tag, kind| {
            if tag != "chrome_popup" {
                return;
            }
            if kind == "ready_for_gesture" {
                let id = hub_rc
                    .borrow()
                    .slots
                    .get("chrome_popup")
                    .and_then(|s| s.browser_id);
                if let Some(id) = id {
                    send_cdp_click_with_gesture(id, "btn-create", 201);
                    let _ = post_delayed_task(
                        ThreadId::UI,
                        Some(&mut SnapshotHyprlandTask::new(
                            hub_rc.clone(),
                            "chrome_during_create".to_owned(),
                        )),
                        1200,
                    );
                }
            } else if kind == "probe_result" || kind == "load_error" {
                finish_hub(hub_rc, false);
            }
        }));

        if cli.coexist {
            spawn_osr_browser(
                &hub,
                "osr_companion",
                &server.url("mode=idle"),
                (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
                None,
                &mut ctx,
            )?;
        }

        let chrome_url = server.url(&format!("mode=native_create&abort_ms={}", cli.abort_ms));
        spawn_chrome_window_browser(&hub, "chrome_popup", &chrome_url, &mut ctx)?;
        arm_deadline(&hub, cli.timeout_ms);
        run_message_loop();

        hub.borrow_mut().release_cef_handles();
        let h = hub.borrow();
        let osr = h.slots.get("osr_companion");
        let chrome = h.slots.get("chrome_popup");
        ChromeNativeOutcome {
            timed_out: h.timed_out,
            osr_style: osr.and_then(|s| s.runtime_style.clone()),
            osr_paints: osr.map(|s| s.paint_count).unwrap_or(0),
            chrome_created: chrome.and_then(|s| s.browser_id).is_some(),
            chrome_style: chrome.and_then(|s| s.runtime_style.clone()),
            chrome_load_error: chrome.and_then(|s| s.load_error.clone()),
            chrome_create_res: chrome.and_then(|s| s.probe_results.first().cloned()),
            chrome_console: chrome.map(|s| s.console_errors.clone()).unwrap_or_default(),
            hyprland_snapshots: h.hyprland_snapshots.clone(),
        }
    };

    let webauthn_log = guard.read_webauthn_cef_log();
    let cef_log_notes = guard.read_filtered_cef_log();
    let cef_log_tail = guard.read_cef_log_tail(25);
    guard.shutdown();

    Ok(json!({
        "case": "passkey-native-chrome",
        "runtime_version": runtime_version,
        "ozone_platform": cli.ozone_platform,
        "wayland_display": env::var("WAYLAND_DISPLAY").ok(),
        "display": env::var("DISPLAY").ok(),
        "coexist_with_alloy_osr": cli.coexist,
        "osr_companion_runtime_style": outcome.osr_style,
        "osr_companion_paint_count": outcome.osr_paints,
        "chrome_popup_created": outcome.chrome_created,
        "chrome_popup_runtime_style": outcome.chrome_style,
        "chrome_popup_load_error": outcome.chrome_load_error,
        "abort_ms": cli.abort_ms,
        "timed_out": outcome.timed_out,
        "native_create": outcome.chrome_create_res,
        "hyprland_own_windows": outcome.hyprland_snapshots,
        "webauthn_cef_log": webauthn_log,
        "console_messages": outcome.chrome_console,
        "cef_log_notes": cef_log_notes,
        "cef_log_tail": cef_log_tail,
    }))
}

// ---------------------------------------------------------------------------
// Case 7: isolation (G6: incognito vs second persistent profile vs agent worker)
// ---------------------------------------------------------------------------

fn run_isolation(
    cli: &ProbeCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let html = fs::read(cli.fixtures_dir.join("passkey-login.html"))?;
    let ext_dir = fs::canonicalize(cli.fixtures_dir.join("ext-vault-sim"))?;
    let server = LocalFixtureServer::start(html)?;

    let is_agent_worker = cli.subcase == "agent-worker";
    let switches = if is_agent_worker {
        AppSwitches {
            disable_extensions: true,
            disable_gpu: cli.disable_gpu,
            ..Default::default()
        }
    } else {
        AppSwitches {
            load_extensions: vec![ext_dir],
            disable_gpu: cli.disable_gpu,
            ..Default::default()
        }
    };

    let guard = CefRuntimeGuard::initialize(main_args, switches, cli.profile_dir.as_deref())?;

    let (timed_out, human_seed, target_isolation, target_storage_read) = {
        let hub = ProbeHub::new();

        if is_agent_worker {
            let mut agent_ctx = make_profile_context(&guard.root_dir.join("agent-disposable"))?;
            hub.borrow_mut().on_event = Some(Box::new(|hub_rc, tag, kind| {
                if tag == "target" && kind == "probe_result" {
                    finish_hub(hub_rc, false);
                }
            }));
            spawn_osr_browser(
                &hub,
                "target",
                &server.url("mode=isolation"),
                (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
                None,
                &mut agent_ctx,
            )?;
            arm_deadline(&hub, cli.timeout_ms);
            run_message_loop();
        } else {
            let mut human_ctx = make_profile_context(&guard.root_dir.join("profile-main"))?;
            let target_ctx = match cli.subcase.as_str() {
                "incognito-context" => make_incognito_context()?,
                "second-profile-context" => {
                    make_profile_context(&guard.root_dir.join("profile-other"))?
                }
                other => bail!("invalid --subcase: {other}"),
            };
            let target_ctx_cb = target_ctx.clone();
            let is_second_profile = cli.subcase == "second-profile-context";
            let url_iso = server.url("mode=isolation");
            let url_storage_read = server.url(&format!("mode=storage_read&nonce={}", cli.nonce));
            let stage = Rc::new(RefCell::new(0u32));
            let stage_cb = stage.clone();

            hub.borrow_mut().on_event = Some(Box::new(move |hub_rc, tag, kind| {
                if kind != "probe_result" {
                    return;
                }
                let cur = *stage_cb.borrow();
                if tag == "human" && cur == 0 {
                    *stage_cb.borrow_mut() = 1;
                    let mut ctx_clone = target_ctx_cb.clone();
                    if let Err(err) = spawn_osr_browser(
                        hub_rc,
                        "target",
                        &url_iso,
                        (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
                        None,
                        &mut ctx_clone,
                    ) {
                        if let Some(slot) = hub_rc.borrow_mut().slots.get_mut("target") {
                            slot.load_error = Some(err.to_string());
                        }
                        finish_hub(hub_rc, false);
                    }
                } else if tag == "target" && cur == 1 {
                    if is_second_profile {
                        // Also check whether the second persistent profile can read
                        // human profile's chrome.storage.local even if --load-extension
                        // injected the extension into it.
                        *stage_cb.borrow_mut() = 2;
                        let tid = hub_rc
                            .borrow()
                            .slots
                            .get("target")
                            .and_then(|s| s.browser_id);
                        if let Some(id) = tid {
                            let _ = post_task(
                                ThreadId::UI,
                                Some(&mut LoadUrlTask::new(id, url_storage_read.clone())),
                            );
                        }
                    } else {
                        finish_hub(hub_rc, false);
                    }
                } else if tag == "target" && cur == 2 {
                    finish_hub(hub_rc, false);
                }
            }));

            spawn_osr_browser(
                &hub,
                "human",
                &server.url(&format!("mode=storage_write&nonce={}", cli.nonce)),
                (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
                None,
                &mut human_ctx,
            )?;
            arm_deadline(&hub, cli.timeout_ms);
            run_message_loop();
        }

        hub.borrow_mut().release_cef_handles();
        let h = hub.borrow();
        (
            h.timed_out,
            h.slots
                .get("human")
                .and_then(|s| s.probe_results.first().cloned()),
            h.slots
                .get("target")
                .and_then(|s| s.probe_results.first().cloned()),
            h.slots
                .get("target")
                .and_then(|s| s.probe_results.get(1).cloned()),
        )
    };

    guard.shutdown();

    let zero_extensions = target_isolation
        .as_ref()
        .and_then(|v| v.get("zero_extensions_injected"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let zero_local_storage_leak = target_isolation
        .as_ref()
        .and_then(|v| v.get("zero_storage_leak"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chrome_storage_leaked = target_storage_read
        .as_ref()
        .and_then(|v| v.pointer("/read/data/probe_nonce"))
        .and_then(Value::as_str)
        .is_some_and(|s| s == cli.nonce);

    Ok(json!({
        "case": "isolation",
        "subcase": cli.subcase,
        "runtime_version": runtime_version,
        "timed_out": timed_out,
        "zero_extensions_injected": zero_extensions,
        "zero_local_storage_leak": zero_local_storage_leak,
        "chrome_storage_leaked_from_human": chrome_storage_leaked,
        "human_seed_result": human_seed,
        "target_isolation_result": target_isolation,
        "target_storage_read_result": target_storage_read,
    }))
}

// ---------------------------------------------------------------------------
// Case 8: cdp-load-unpacked (test dynamic extension loading via in-process CDP)
// ---------------------------------------------------------------------------

fn run_cdp_load_unpacked(
    cli: &ProbeCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let html = fs::read(cli.fixtures_dir.join("passkey-login.html"))?;
    let ext_dir = fs::canonicalize(cli.fixtures_dir.join("ext-vault-sim"))?;
    let server = LocalFixtureServer::start(html)?;

    let guard = CefRuntimeGuard::initialize(
        main_args,
        AppSwitches {
            disable_gpu: cli.disable_gpu,
            ..Default::default()
        },
        None,
    )?;

    let (timed_out, cdp_results) = {
        let mut ctx = make_profile_context(&guard.root_dir.join("profile-main"))?;
        let hub = ProbeHub::new();
        let sent = Rc::new(RefCell::new(false));
        let sent_cb = sent.clone();
        let ext_path_str = ext_dir.to_string_lossy().into_owned();

        hub.borrow_mut().on_event = Some(Box::new(move |hub_rc, tag, kind| {
            if tag == "main" && kind == "load_end" && !*sent_cb.borrow() {
                *sent_cb.borrow_mut() = true;
                let id = hub_rc.borrow().slots.get("main").and_then(|s| s.browser_id);
                if let Some(id) = id {
                    let payload = json!({
                        "id": 77,
                        "method": "Extensions.loadUnpacked",
                        "params": { "path": ext_path_str }
                    })
                    .to_string();
                    let _ = post_task(ThreadId::UI, Some(&mut SendCdpTask::new(id, payload)));
                }
            } else if kind == "cdp_result" {
                finish_hub(hub_rc, false);
            }
        }));

        hub.borrow_mut()
            .ensure_slot("main", (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT), None);
        if let Some(slot) = hub.borrow_mut().slots.get_mut("main") {
            slot.attach_cdp_observer = true;
        }
        spawn_osr_browser(
            &hub,
            "main",
            &server.url("mode=idle"),
            (MAIN_VIEW_WIDTH, MAIN_VIEW_HEIGHT),
            None,
            &mut ctx,
        )?;
        arm_deadline(&hub, cli.timeout_ms);
        run_message_loop();

        hub.borrow_mut().release_cef_handles();
        let h = hub.borrow();
        (h.timed_out, h.cdp_results.clone())
    };

    guard.shutdown();

    let supported = cdp_results
        .first()
        .and_then(|v| v.get("success"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(json!({
        "case": "cdp-load-unpacked",
        "runtime_version": runtime_version,
        "extension_dir": ext_dir.to_string_lossy(),
        "supported": supported,
        "timed_out": timed_out,
        "cdp_results": cdp_results,
    }))
}

// ---------------------------------------------------------------------------
// Case 9: host-audit (pure read-only Linux / Asahi hardware & vault audit)
// ---------------------------------------------------------------------------

fn run_cmd_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    let mut text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.is_empty() {
        text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    }
    Some(text)
}

fn find_in_path(bin: &str) -> Option<String> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn is_fido_report_descriptor(bytes: &[u8]) -> bool {
    // HID Usage Page FIDO Alliance (0xF1D0) encoded as 2-byte Global Usage Page: 0x06 0xD0 0xF1
    bytes.windows(3).any(|w| w == [0x06, 0xd0, 0xf1])
}

fn audit_hidraw() -> Vec<Value> {
    let mut devices = Vec::new();
    let Ok(entries) = fs::read_dir("/dev") else {
        return devices;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("hidraw"))
        })
        .collect();
    paths.sort();

    for path in paths {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        let meta = fs::metadata(&path).ok();
        let mode_octal = meta.as_ref().map(|m| format!("{:04o}", m.mode() & 0o7777));
        let uid = meta.as_ref().map(MetadataExt::uid);
        let gid = meta.as_ref().map(MetadataExt::gid);
        let readable = fs::File::open(&path).is_ok();
        let writable = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .is_ok();

        let sys_uevent = fs::read_to_string(format!("/sys/class/hidraw/{name}/device/uevent"))
            .unwrap_or_default();
        let hid_name = sys_uevent
            .lines()
            .find_map(|l| l.strip_prefix("HID_NAME="))
            .map(ToOwned::to_owned);
        let hid_id = sys_uevent
            .lines()
            .find_map(|l| l.strip_prefix("HID_ID="))
            .map(ToOwned::to_owned);
        let fido_usage_page =
            fs::read(format!("/sys/class/hidraw/{name}/device/report_descriptor"))
                .map(|b| is_fido_report_descriptor(&b))
                .unwrap_or(false);

        devices.push(json!({
            "path": path.to_string_lossy(),
            "mode": mode_octal,
            "uid": uid,
            "gid": gid,
            "user_readable": readable,
            "user_read_write": writable,
            "hid_name": hid_name,
            "hid_id": hid_id,
            "fido_u2f_ctap_usage_page": fido_usage_page,
        }));
    }
    devices
}

fn audit_native_messaging_dir(path: &Path) -> Value {
    if !path.exists() {
        return json!({
            "path": path.to_string_lossy(),
            "exists": false,
            "manifests": [],
        });
    }
    let mut manifests: Vec<String> = fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.ends_with(".json").then_some(name)
        })
        .collect();
    manifests.sort();
    json!({
        "path": path.to_string_lossy(),
        "exists": true,
        "manifests": manifests,
    })
}

fn run_host_audit(runtime_version: &str) -> Value {
    let page_bytes = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let kernel = run_cmd_stdout("uname", &["-srm"]);
    let os_pretty = fs::read_to_string("/etc/os-release").ok().and_then(|s| {
        s.lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|v| v.trim_matches('"').to_owned())
    });

    let hidraw = audit_hidraw();
    let fido_device_present = hidraw
        .iter()
        .any(|d| d["fido_u2f_ctap_usage_page"].as_bool() == Some(true));

    let bt_service = run_cmd_stdout("systemctl", &["is-active", "bluetooth.service"]);
    let bluez_dbus = Command::new("busctl")
        .args(["status", "org.bluez"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let bt_adapter_powered = run_cmd_stdout("bluetoothctl", &["show"]).map(|out| {
        out.lines()
            .find_map(|l| l.trim().strip_prefix("Powered:"))
            .map(|v| v.trim().to_owned())
    });

    let vault_bins = [
        "1password",
        "op",
        "bitwarden",
        "bw",
        "rbw",
        "keepassxc",
        "keepassxc-cli",
        "keepassxc-proxy",
        "pass",
        "gopass",
    ];
    let mut vault_clis = BTreeMap::new();
    for bin in vault_bins {
        vault_clis.insert(bin, find_in_path(bin));
    }

    let home = env::var("HOME").map(PathBuf::from).unwrap_or_default();
    let nm_dirs = vec![
        audit_native_messaging_dir(&home.join(".config/omasium/NativeMessagingHosts")),
        audit_native_messaging_dir(Path::new("/etc/omasium/native-messaging-hosts")),
        audit_native_messaging_dir(&home.join(".config/chromium/NativeMessagingHosts")),
        audit_native_messaging_dir(Path::new("/etc/chromium/native-messaging-hosts")),
        audit_native_messaging_dir(&home.join(".config/google-chrome/NativeMessagingHosts")),
        audit_native_messaging_dir(Path::new("/etc/opt/chrome/native-messaging-hosts")),
    ];

    let op_allowlist_path = Path::new("/etc/1password/custom_allowed_browsers");
    let op_allowlist = if op_allowlist_path.exists() {
        let meta = fs::metadata(op_allowlist_path).ok();
        let text = fs::read_to_string(op_allowlist_path).ok();
        let entries: Vec<String> = text
            .as_deref()
            .map(|t| {
                t.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with('#'))
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        json!({
            "path": op_allowlist_path.to_string_lossy(),
            "exists": true,
            "mode": meta.as_ref().map(|m| format!("{:04o}", m.mode() & 0o7777)),
            "contains_omasium": entries.iter().any(|e| e == "omasium"),
            "contains_omasium_cef": entries.iter().any(|e| e == "omasium-cef"),
            "entry_count": entries.len(),
        })
    } else {
        json!({
            "path": op_allowlist_path.to_string_lossy(),
            "exists": false,
        })
    };

    json!({
        "case": "host-audit",
        "ok": true,
        "api_surface": api_surface_report(runtime_version),
        "host": {
            "arch": env::consts::ARCH,
            "os": os_pretty,
            "kernel": kernel,
            "page_bytes": page_bytes,
            "wayland_display": env::var("WAYLAND_DISPLAY").ok(),
            "display": env::var("DISPLAY").ok(),
            "xdg_current_desktop": env::var("XDG_CURRENT_DESKTOP").ok(),
            "xdg_session_type": env::var("XDG_SESSION_TYPE").ok(),
        },
        "hidraw": {
            "device_count": hidraw.len(),
            "fido_u2f_ctap_device_present": fido_device_present,
            "devices": hidraw,
        },
        "bluetooth": {
            "systemd_bluetooth_service": bt_service,
            "org_bluez_dbus_ready": bluez_dbus,
            "adapter_powered": bt_adapter_powered,
        },
        "vault_clis": vault_clis,
        "native_messaging_dirs": nm_dirs,
        "onepassword_custom_allowed_browsers": op_allowlist,
    })
}
