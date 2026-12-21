//! Phase 3 Compatibility Gates (`BWB-1451` visible-page CLI automation,
//! `BWB-1454` confined external worker owned-frame display & isolation, and
//! `BWB-1457` everyday site / media / codec / WebGL2 / Wasm / PDF / portal /
//! 16 KiB page compatibility matrix) on pinned CEF 158.
//!
//! Invoked via `omasium-cef --probe-compat <case> [--json] [options]`.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use cef::*;
use omasium::Update;
use omasium::accessibility::{
    A11yAction, A11yActionOutcome, A11yActionRequest, A11yActionStatus, A11yDocumentState,
    A11yNodeKey, A11yRect, A11yRole,
};
use omasium::pointer::{FLAG_LEFT_BUTTON, PointerAction, PointerButton};
use omasium::ram_telemetry::{self, ProcessRole};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::accessibility::A11yBridge;
use super::pointer;

const CLI_VIEW_WIDTH: i32 = 1024;
const CLI_VIEW_HEIGHT: i32 = 768;
const POPUP_VIEW_WIDTH: i32 = 480;
const POPUP_VIEW_HEIGHT: i32 = 360;
const WORKER_VIEW_WIDTH: i32 = 640;
const WORKER_VIEW_HEIGHT: i32 = 400;
const MEDIA_VIEW_WIDTH: i32 = 800;
const MEDIA_VIEW_HEIGHT: i32 = 600;

// ============================================================================
// CLI options & entry point
// ============================================================================

#[derive(Debug, Clone)]
struct CompatCli {
    case: String,
    json: bool,
    fixtures_dir: PathBuf,
    ozone_platform: Option<String>,
    disable_gpu: bool,
    worker_socket: Option<PathBuf>,
    worker_url: Option<String>,
}

impl CompatCli {
    fn parse() -> Result<Self> {
        let mut args = env::args().skip(2);
        let case = args.next().context(
            "missing --probe-compat <case> (expected: cli-visible, confined-worker, sites-media-16k)",
        )?;
        let default_fixtures =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/compat-probe");
        let mut cli = Self {
            case,
            json: false,
            fixtures_dir: default_fixtures,
            ozone_platform: None,
            disable_gpu: false,
            worker_socket: None,
            worker_url: None,
        };
        while let Some(arg) = args.next() {
            if arg == "--json" {
                cli.json = true;
            } else if arg == "--disable-gpu" {
                cli.disable_gpu = true;
            } else if let Some(v) = arg.strip_prefix("--fixtures-dir=") {
                cli.fixtures_dir = PathBuf::from(v);
            } else if arg == "--fixtures-dir" {
                cli.fixtures_dir =
                    PathBuf::from(args.next().context("--fixtures-dir requires a path")?);
            } else if let Some(v) = arg.strip_prefix("--ozone-platform=") {
                cli.ozone_platform = Some(v.to_owned());
            } else if arg == "--ozone-platform" {
                cli.ozone_platform = Some(args.next().context("--ozone-platform requires value")?);
            } else if let Some(v) = arg.strip_prefix("--worker-socket=") {
                cli.worker_socket = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--worker-url=") {
                cli.worker_url = Some(v.to_owned());
            }
            // Ignore additional Chromium switches (e.g. --disable-extensions, --disable-features=...)
        }
        Ok(cli)
    }
}

pub fn run(runtime_version: &str, main_args: Option<&MainArgs>) -> Result<()> {
    let cli = CompatCli::parse()?;
    let started = Instant::now();
    let payload = match cli.case.as_str() {
        "cli-visible" => run_cli_visible(&cli, runtime_version, main_args)?,
        "confined-worker" => run_confined_worker_coordinator(&cli, runtime_version)?,
        "confined-worker-child" => run_confined_worker_child(&cli, main_args)?,
        "sites-media-16k" => run_sites_media_16k_coordinator(&cli, runtime_version)?,
        "sites-media-child" => run_sites_media_child(&cli, runtime_version, main_args)?,
        "churn-worker" => run_churn_worker(&cli, main_args)?,
        other => bail!(
            "unknown --probe-compat case {other:?} (expected: cli-visible, confined-worker, sites-media-16k)"
        ),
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

    let ok = output.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
    ensure!(ok, "compat probe case {} reported ok=false", cli.case);
    Ok(())
}

// ============================================================================
// Shared CEF initialization guard & switch customization
// ============================================================================

#[derive(Clone, Default)]
struct CompatSwitches {
    disable_extensions: bool,
    ozone_platform: Option<String>,
    disable_gpu: bool,
    extra_switches: Vec<(String, Option<String>)>,
}

wrap_app! {
    struct CompatApp {
        switches: Arc<CompatSwitches>,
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
            cl.append_switch(Some(&"disable-background-networking".into()));
            cl.append_switch(Some(&"disable-component-update".into()));
            cl.append_switch(Some(&"disable-sync".into()));
            cl.append_switch(Some(&"no-first-run".into()));
            if self.switches.disable_extensions {
                cl.append_switch(Some(&"disable-extensions".into()));
            }
            let resolved_ozone = self.switches.ozone_platform.clone().or_else(|| {
                let has_wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
                if has_wayland {
                    Some("wayland".to_owned())
                } else {
                    Some("headless".to_owned())
                }
            });
            if let Some(ref platform) = resolved_ozone {
                cl.append_switch_with_value(
                    Some(&"ozone-platform".into()),
                    Some(&platform.as_str().into()),
                );
                if platform == "wayland" {
                    cl.append_switch_with_value(
                        Some(&"disable-features".into()),
                        Some(&"WaylandFractionalScaleV1".into()),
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
    }
}

struct CompatCefGuard {
    root_dir: PathBuf,
    _owned_temp: Option<tempfile::TempDir>,
}

impl CompatCefGuard {
    fn initialize(
        main_args: Option<&MainArgs>,
        switches: CompatSwitches,
        explicit_root: Option<&Path>,
    ) -> Result<Self> {
        let exe = env::current_exe()?;
        let dir = exe.parent().context("missing executable directory")?;
        let (root_dir, owned_temp) = if let Some(path) = explicit_root {
            fs::create_dir_all(path)?;
            (fs::canonicalize(path)?, None)
        } else {
            let td = tempfile::Builder::new()
                .prefix("om-compat-")
                .tempdir_in("/tmp")?;
            let p = fs::canonicalize(td.path())?;
            (p, Some(td))
        };
        let log_path = root_dir.join("cef.log");
        let mut app = CompatApp::new(Arc::new(switches));
        let settings = cef::Settings {
            browser_subprocess_path: exe.to_string_lossy().as_ref().into(),
            resources_dir_path: dir.to_string_lossy().as_ref().into(),
            locales_dir_path: dir.join("locales").to_string_lossy().as_ref().into(),
            root_cache_path: root_dir.to_string_lossy().as_ref().into(),
            cache_path: root_dir.to_string_lossy().as_ref().into(),
            log_file: log_path.to_string_lossy().as_ref().into(),
            log_severity: LogSeverity::WARNING,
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
        })
    }

    fn shutdown(self) {
        cef::shutdown();
        drop(self._owned_temp);
    }
}

// ============================================================================
// Deterministic dual-origin local HTTP fixture server
// ============================================================================

struct CompatHttpServer {
    primary_origin: String,
    shutdown: Arc<AtomicBool>,
    wake_addrs: Vec<String>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl CompatHttpServer {
    fn start(fixtures_dir: &Path) -> Result<Self> {
        let fixtures = fs::canonicalize(fixtures_dir).with_context(|| {
            format!(
                "compat fixtures directory missing: {}",
                fixtures_dir.display()
            )
        })?;
        let listener1 = TcpListener::bind("127.0.0.1:0").context("bind 127.0.0.1:0")?;
        let listener2 = TcpListener::bind("127.0.0.2:0").context("bind 127.0.0.2:0")?;
        let addr1 = listener1.local_addr()?;
        let addr2 = listener2.local_addr()?;
        let primary_origin = format!("http://127.0.0.1:{}", addr1.port());
        let secondary_origin = format!("http://127.0.0.2:{}", addr2.port());
        let shutdown = Arc::new(AtomicBool::new(false));

        let mut threads = Vec::new();
        for (idx, listener) in [(1, listener1), (2, listener2)] {
            let stop = Arc::clone(&shutdown);
            let dir = fixtures.clone();
            let cross = secondary_origin.clone();
            let handle = thread::Builder::new()
                .name(format!("compat-http-{idx}"))
                .spawn(move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let Ok(stream) = stream else { continue };
                        let dir_ref = dir.clone();
                        let cross_ref = cross.clone();
                        thread::spawn(move || {
                            let _ = serve_fixture_request(stream, &dir_ref, &cross_ref);
                        });
                    }
                })
                .context("spawn compat HTTP thread")?;
            threads.push(handle);
        }

        Ok(Self {
            primary_origin,
            shutdown,
            wake_addrs: vec![addr1.to_string(), addr2.to_string()],
            threads,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.primary_origin, path)
    }
}

impl Drop for CompatHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        for addr in &self.wake_addrs {
            let _ = TcpStream::connect(addr);
        }
        for h in self.threads.drain(..) {
            let _ = h.join();
        }
    }
}

// Single byte ranges used by the local progressive playback fixtures.
fn media_range(value: &str, len: usize) -> Option<std::ops::Range<usize>> {
    let (a, b) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
    let (start, end) = if a.is_empty() {
        (len.saturating_sub(b.parse().ok()?), len)
    } else {
        let start = a.parse().ok()?;
        let end = if b.is_empty() {
            len
        } else {
            b.parse::<usize>().ok()?.saturating_add(1).min(len)
        };
        (start, end)
    };
    (start < end).then_some(start..end)
}

#[test]
fn fixture_ranges_cover_seek_suffix_and_unavailable_data() {
    assert_eq!(media_range("bytes=10-19", 42), Some(10..20));
    assert_eq!(media_range("bytes=10-", 42), Some(10..42));
    assert_eq!(media_range("bytes=-12", 42), Some(30..42));
    assert_eq!(media_range("bytes=39-100", 42), Some(39..42));
    for malformed in [
        "bytes=42-",
        "bytes=-0",
        "bytes=1-2,3-4",
        "bytes=3-2",
        "bytes=-",
    ] {
        assert_eq!(media_range(malformed, 42), None);
    }
}

fn serve_fixture_request(
    mut stream: TcpStream,
    fixtures_dir: &Path,
    cross_origin: &str,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf)?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let raw_target = req
        .lines()
        .next()
        .and_then(|l| l.split_ascii_whitespace().nth(1))
        .unwrap_or("/");
    let clean_path = raw_target.split('?').next().unwrap_or("/");

    if clean_path == "/favicon.ico" {
        stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
        return stream.flush();
    }

    let rel = clean_path.trim_start_matches('/');
    let rel = if rel.is_empty() {
        "cli-automation.html"
    } else {
        rel
    };

    if rel.contains("..") || rel.contains('/') {
        let body = b"forbidden";
        let hdr = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(hdr.as_bytes())?;
        stream.write_all(body)?;
        return stream.flush();
    }

    let file_path = fixtures_dir.join(rel);
    let Ok(mut body) = fs::read(&file_path) else {
        let body = b"not found";
        let hdr = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(hdr.as_bytes())?;
        stream.write_all(body)?;
        return stream.flush();
    };

    let content_type = match file_path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("pdf") => "application/pdf",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("m4a") => "audio/mp4",
        Some("wav") => "audio/wav",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    };

    if rel == "cli-automation.html"
        && let Ok(text) = String::from_utf8(body.clone())
    {
        body = text.replace("__CROSS_ORIGIN__", cross_origin).into_bytes();
    }

    let len = body.len();
    let mut status = "200 OK";
    let mut extra = String::new();
    let mut data = body.as_slice();
    if content_type.starts_with("video/") || content_type.starts_with("audio/") {
        extra.push_str("Accept-Ranges: bytes\r\n");
        if let Some((_, value)) = req
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case("range"))
        {
            if let Some(range) = media_range(value, len) {
                status = "206 Partial Content";
                extra.push_str(&format!(
                    "Content-Range: bytes {}-{}/{len}\r\n",
                    range.start,
                    range.end - 1
                ));
                data = &body[range];
            } else {
                status = "416 Range Not Satisfiable";
                extra.push_str(&format!("Content-Range: bytes */{len}\r\n"));
                data = &[];
            }
        }
    }
    write!(
        stream,
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         {extra}Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Connection: close\r\n\r\n",
        data.len()
    )?;
    stream.write_all(data)?;
    stream.flush()
}

// ============================================================================
// Shared UI-thread CDP broker & browser registry (for in-process CEF cases)
// ============================================================================

#[derive(Debug)]
struct CdpReply {
    success: bool,
    payload: Value,
}

#[derive(Clone, Debug)]
struct AttachedTarget {
    session_id: String,
    target_type: String,
    url: String,
}

#[derive(Default)]
struct CdpBroker {
    next_id: i32,
    pending: HashMap<(i32, i32), mpsc::Sender<CdpReply>>,
    attached_targets: Vec<AttachedTarget>,
}

impl CdpBroker {
    fn alloc(&mut self, browser_id: i32, tx: mpsc::Sender<CdpReply>) -> i32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.pending.insert((browser_id, id), tx);
        id
    }

    fn complete(&mut self, browser_id: i32, message_id: i32, success: bool, bytes: Option<&[u8]>) {
        if let Some(tx) = self.pending.remove(&(browser_id, message_id)) {
            let payload = bytes
                .and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or(Value::Null);
            let _ = tx.send(CdpReply { success, payload });
        }
    }

    fn handle_raw_message(&mut self, browser_id: i32, bytes: &[u8]) {
        let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
            return;
        };
        if let Some(id) = val
            .get("id")
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
            && let Some(tx) = self.pending.remove(&(browser_id, id))
        {
            if let Some(err) = val.get("error") {
                let _ = tx.send(CdpReply {
                    success: false,
                    payload: err.clone(),
                });
            } else {
                let _ = tx.send(CdpReply {
                    success: true,
                    payload: val.get("result").cloned().unwrap_or(Value::Null),
                });
            }
            return;
        }
        if val.get("method").and_then(|v| v.as_str()) == Some("Target.attachedToTarget")
            && let Some(params) = val.get("params")
            && let Some(sid) = params.get("sessionId").and_then(|v| v.as_str())
        {
            let target_type = params
                .pointer("/targetInfo/type")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let url = params
                .pointer("/targetInfo/url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            if !self.attached_targets.iter().any(|t| t.session_id == sid) {
                self.attached_targets.push(AttachedTarget {
                    session_id: sid.to_owned(),
                    target_type,
                    url,
                });
            }
        }
    }
}

wrap_dev_tools_message_observer! {
    struct CompatCdpObserver {
        cdp: Arc<Mutex<CdpBroker>>,
    }
    impl DevToolsMessageObserver {
        fn on_dev_tools_message(
            &self,
            browser: Option<&mut Browser>,
            message: Option<&[u8]>,
        ) -> i32 {
            if let (Some(browser), Some(bytes)) = (browser, message) {
                self.cdp
                    .lock()
                    .unwrap()
                    .handle_raw_message(browser.identifier(), bytes);
            }
            // Return 0 so CEF still dispatches to other observers (e.g. A11yBridge).
            0
        }

        fn on_dev_tools_method_result(
            &self,
            browser: Option<&mut Browser>,
            message_id: i32,
            success: i32,
            result: Option<&[u8]>,
        ) {
            let Some(browser) = browser else { return };
            self.cdp
                .lock()
                .unwrap()
                .complete(browser.identifier(), message_id, success != 0, result);
        }
    }
}

#[derive(Default)]
struct CompatUiRegistry {
    browsers: HashMap<i32, Browser>,
    registrations: HashMap<i32, Vec<Registration>>,
    shutting_down: bool,
}

thread_local! {
    static COMPAT_UI_REG: RefCell<CompatUiRegistry> = RefCell::new(CompatUiRegistry::default());
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// ============================================================================
// CASE 1: `cli-visible` (BWB-1451 / BWB-1452 / BWB-1453)
// ============================================================================

#[derive(Clone, Debug)]
struct FrameSummary {
    width: u32,
    height: u32,
    non_blank_pixels: u64,
    checksum: u64,
}

#[derive(Clone, Debug)]
enum CliA11yEvent {
    TreeChanged,
    ActionResult(A11yActionOutcome),
}

type A11ySubscribers = Arc<Mutex<Vec<mpsc::Sender<(u64, CliA11yEvent)>>>>;

struct CliTabShared {
    label: &'static str,
    width: i32,
    height: i32,
    browser_id: AtomicI32,
    document: AtomicU64,
    software_paints: AtomicU64,
    last_frame: Mutex<Option<FrameSummary>>,
    a11y: Arc<A11yBridge>,
    cdp: Arc<Mutex<CdpBroker>>,
    load_events: Mutex<Vec<mpsc::Sender<(u64, String)>>>,
    update_subscribers: A11ySubscribers,
    closed: AtomicBool,
    close_notify: Mutex<Option<mpsc::Sender<()>>>,
}

impl CliTabShared {
    fn new(label: &'static str, width: i32, height: i32, cdp: Arc<Mutex<CdpBroker>>) -> Arc<Self> {
        let subscribers: A11ySubscribers = Arc::new(Mutex::new(Vec::new()));
        let sub_clone = Arc::clone(&subscribers);
        let a11y = A11yBridge::new(Arc::new(move |doc, update| {
            let ev = match update {
                Update::A11yActionResult(outcome) => CliA11yEvent::ActionResult(outcome),
                _ => CliA11yEvent::TreeChanged,
            };
            let mut guard = sub_clone.lock().unwrap();
            guard.retain(|tx| tx.send((doc, ev.clone())).is_ok());
        }));
        Arc::new(Self {
            label,
            width,
            height,
            browser_id: AtomicI32::new(0),
            document: AtomicU64::new(0),
            software_paints: AtomicU64::new(0),
            last_frame: Mutex::new(None),
            a11y,
            cdp,
            load_events: Mutex::new(Vec::new()),
            update_subscribers: subscribers,
            closed: AtomicBool::new(false),
            close_notify: Mutex::new(None),
        })
    }

    fn subscribe_updates(&self) -> mpsc::Receiver<(u64, CliA11yEvent)> {
        let (tx, rx) = mpsc::channel();
        self.update_subscribers.lock().unwrap().push(tx);
        rx
    }

    fn subscribe_loads(&self) -> mpsc::Receiver<(u64, String)> {
        let (tx, rx) = mpsc::channel();
        self.load_events.lock().unwrap().push(tx);
        rx
    }

    fn notify_load(&self, doc: u64, url: String) {
        let mut guard = self.load_events.lock().unwrap();
        guard.retain(|tx| tx.send((doc, url.clone())).is_ok());
    }
}

struct PopupTracker {
    on_before_popup_count: AtomicU64,
    last_target_url: Mutex<Option<String>>,
    popup_tab: Arc<CliTabShared>,
}

wrap_client! {
    struct CliTabClient {
        tab: Arc<CliTabShared>,
        popup_tracker: Option<Arc<PopupTracker>>,
    }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(CliRenderHandler::new(Arc::clone(&self.tab)))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(CliLoadHandler::new(Arc::clone(&self.tab)))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(CliLifeSpanHandler::new(
                Arc::clone(&self.tab),
                self.popup_tracker.clone(),
            ))
        }
    }
}

wrap_render_handler! {
    struct CliRenderHandler {
        tab: Arc<CliTabShared>,
    }
    impl RenderHandler {
        fn accessibility_handler(&self) -> Option<AccessibilityHandler> {
            Some(self.tab.a11y.handler())
        }

        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = Rect {
                    width: self.tab.width,
                    height: self.tab.height,
                    ..Default::default()
                };
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> i32 {
            let Some(info) = info else { return 0 };
            let screen = Rect {
                width: self.tab.width,
                height: self.tab.height,
                ..Default::default()
            };
            info.device_scale_factor = 1.0;
            info.depth = 24;
            info.depth_per_component = 8;
            info.is_monochrome = 0;
            info.rect = screen.clone();
            info.available_rect = screen;
            1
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
            let len = (width as usize) * (height as usize) * 4;
            // SAFETY: CEF owns the BGRA buffer for the duration of `on_paint`.
            let bytes = unsafe { std::slice::from_raw_parts(buffer, len) };
            let mut non_blank = 0u64;
            for px in bytes.as_chunks::<4>().0.iter().step_by(16) {
                if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                    non_blank += 1;
                }
            }
            let checksum = fnv1a_64(&bytes[..bytes.len().min(65_536)]);
            *self.tab.last_frame.lock().unwrap() = Some(FrameSummary {
                width: width as u32,
                height: height as u32,
                non_blank_pixels: non_blank,
                checksum,
            });
            self.tab.software_paints.fetch_add(1, Ordering::Relaxed);
        }
    }
}

wrap_load_handler! {
    struct CliLoadHandler {
        tab: Arc<CliTabShared>,
    }
    impl LoadHandler {
        fn on_load_start(
            &self,
            browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _transition: TransitionType,
        ) {
            let Some(frame) = frame.filter(|f| f.is_main() != 0) else {
                return;
            };
            let _ = frame.url();
            let doc = self.tab.document.fetch_add(1, Ordering::Relaxed) + 1;
            self.tab.a11y.on_document_committed(doc);
            if let Some(host) = browser.and_then(|b| b.host()) {
                self.tab.a11y.set_enabled(&host, true);
            }
        }

        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _http_status: i32,
        ) {
            let Some(frame) = frame.filter(|f| f.is_main() != 0) else {
                return;
            };
            let url = CefString::from(&frame.url()).to_string();
            let doc = self.tab.document.load(Ordering::Relaxed);
            self.tab.notify_load(doc, url);
        }
    }
}

wrap_life_span_handler! {
    struct CliLifeSpanHandler {
        tab: Arc<CliTabShared>,
        popup_tracker: Option<Arc<PopupTracker>>,
    }
    impl LifeSpanHandler {
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: i32,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            _target_disposition: WindowOpenDisposition,
            _user_gesture: i32,
            _popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut i32>,
        ) -> i32 {
            let Some(tracker) = &self.popup_tracker else {
                return 1;
            };
            tracker.on_before_popup_count.fetch_add(1, Ordering::Relaxed);
            if let Some(url) = target_url {
                *tracker.last_target_url.lock().unwrap() = Some(url.to_string());
            }
            if let Some(wi) = window_info {
                wi.windowless_rendering_enabled = 1;
                wi.parent_window = 0;
                wi.runtime_style = RuntimeStyle::ALLOY;
            }
            if let Some(bs) = settings {
                bs.windowless_frame_rate = 30;
            }
            if let Some(slot) = client {
                *slot = Some(CliTabClient::new(Arc::clone(&tracker.popup_tab), None));
            }
            0
        }

        fn on_after_created(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            self.tab.browser_id.store(bid, Ordering::Relaxed);
            let mut regs = Vec::new();
            if let Some(host) = browser.host() {
                host.notify_screen_info_changed();
                if let Some(reg) = self.tab.a11y.attach_observer(&host) {
                    regs.push(reg);
                }
                let mut cdp_obs = CompatCdpObserver::new(Arc::clone(&self.tab.cdp));
                if let Some(reg) = host.add_dev_tools_message_observer(Some(&mut cdp_obs)) {
                    regs.push(reg);
                }
                self.tab.a11y.set_enabled(&host, true);
            }
            COMPAT_UI_REG.with(|reg| {
                let mut r = reg.borrow_mut();
                r.browsers.insert(bid, browser.clone());
                r.registrations.insert(bid, regs);
            });
            if self.tab.label == "popup"
                && let Some(tx) = POPUP_CREATED_HOOK.with(|h| h.borrow_mut().take())
            {
                let _ = tx.send(bid);
            }
        }

        fn on_before_close(&self, browser: Option<&mut Browser>) {
            let closed_id = browser
                .map(|b| b.identifier())
                .unwrap_or_else(|| self.tab.browser_id.load(Ordering::Relaxed));
            self.tab.closed.store(true, Ordering::Relaxed);
            if let Some(tx) = self.tab.close_notify.lock().unwrap().take() {
                let _ = tx.send(());
            }
            COMPAT_UI_REG.with(|reg| {
                let mut r = reg.borrow_mut();
                r.registrations.remove(&closed_id);
                r.browsers.remove(&closed_id);
                if r.shutting_down && r.browsers.is_empty() {
                    quit_message_loop();
                }
            });
        }
    }
}

thread_local! {
    static POPUP_CREATED_HOOK: RefCell<Option<mpsc::Sender<i32>>> = const { RefCell::new(None) };
}

enum CliUiCmd {
    CreateMain {
        tab: Arc<CliTabShared>,
        popup_tracker: Arc<PopupTracker>,
        popup_created_tx: mpsc::Sender<i32>,
        url: String,
        reply: mpsc::Sender<Result<i32>>,
    },
    DispatchA11y {
        tab: Arc<CliTabShared>,
        request: A11yActionRequest,
        reply: mpsc::Sender<Result<()>>,
    },
    ClickPoint {
        browser_id: i32,
        x: f32,
        y: f32,
        reply: mpsc::Sender<Result<()>>,
    },
    SendCdp {
        browser_id: i32,
        cdp: Arc<Mutex<CdpBroker>>,
        session_id: Option<String>,
        method: String,
        params: Value,
        reply: mpsc::Sender<Result<mpsc::Receiver<CdpReply>>>,
    },
    CloseBrowser {
        browser_id: i32,
        reply: mpsc::Sender<Result<()>>,
    },
    ShutdownAll,
}

wrap_task! {
    struct RunCliUiCmd {
        cmd: Arc<Mutex<Option<CliUiCmd>>>,
    }
    impl Task {
        fn execute(&self) {
            let Some(cmd) = self.cmd.lock().unwrap().take() else { return };
            match cmd {
                CliUiCmd::CreateMain {
                    tab,
                    popup_tracker,
                    popup_created_tx,
                    url,
                    reply,
                } => {
                    let res = (|| -> Result<i32> {
                        POPUP_CREATED_HOOK.with(|h| {
                            *h.borrow_mut() = Some(popup_created_tx);
                        });
                        let mut client = CliTabClient::new(Arc::clone(&tab), Some(popup_tracker));
                        let winfo = WindowInfo::default().set_as_windowless(0);
                        let bsettings = BrowserSettings {
                            windowless_frame_rate: 30,
                            ..Default::default()
                        };
                        let browser = browser_host_create_browser_sync(
                            Some(&winfo),
                            Some(&mut client),
                            Some(&url.as_str().into()),
                            Some(&bsettings),
                            None,
                            None,
                        )
                        .context("create_browser_sync returned None for cli-visible")?;
                        Ok(browser.identifier())
                    })();
                    let _ = reply.send(res);
                }
                CliUiCmd::DispatchA11y {
                    tab,
                    request,
                    reply,
                } => {
                    let res = (|| -> Result<()> {
                        let bid = tab.browser_id.load(Ordering::Relaxed);
                        let browser = COMPAT_UI_REG.with(|reg| {
                            reg.borrow()
                                .browsers
                                .get(&bid)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {bid}"))
                        })?;
                        let host = browser.host().context("missing host")?;
                        tab.a11y.dispatch_action(&host, request);
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                CliUiCmd::ClickPoint {
                    browser_id,
                    x,
                    y,
                    reply,
                } => {
                    let res = (|| -> Result<()> {
                        let browser = COMPAT_UI_REG.with(|reg| {
                            reg.borrow()
                                .browsers
                                .get(&browser_id)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {browser_id}"))
                        })?;
                        let host = browser.host().context("missing host")?;
                        host.set_focus(1);
                        pointer::dispatch_pointer(&host, x, y, 0, &PointerAction::Move);
                        pointer::dispatch_pointer(
                            &host,
                            x,
                            y,
                            FLAG_LEFT_BUTTON,
                            &PointerAction::Button {
                                button: PointerButton::Left,
                                down: true,
                                count: 1,
                            },
                        );
                        pointer::dispatch_pointer(
                            &host,
                            x,
                            y,
                            0,
                            &PointerAction::Button {
                                button: PointerButton::Left,
                                down: false,
                                count: 1,
                            },
                        );
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                CliUiCmd::SendCdp {
                    browser_id,
                    cdp,
                    session_id,
                    method,
                    params,
                    reply,
                } => {
                    let res = (|| -> Result<mpsc::Receiver<CdpReply>> {
                        let browser = COMPAT_UI_REG.with(|reg| {
                            reg.borrow()
                                .browsers
                                .get(&browser_id)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {browser_id}"))
                        })?;
                        let host = browser.host().context("missing host")?;
                        let (tx, rx) = mpsc::channel();
                        let id = cdp.lock().unwrap().alloc(browser_id, tx);
                        let payload = match session_id {
                            Some(sid) => json!({
                                "id": id,
                                "sessionId": sid,
                                "method": method,
                                "params": params,
                            }),
                            None => json!({
                                "id": id,
                                "method": method,
                                "params": params,
                            }),
                        };
                        let bytes = serde_json::to_vec(&payload)?;
                        if host.send_dev_tools_message(Some(&bytes)) == 0 {
                            cdp.lock().unwrap().pending.remove(&(browser_id, id));
                            bail!("send_dev_tools_message rejected {method}");
                        }
                        Ok(rx)
                    })();
                    let _ = reply.send(res);
                }
                CliUiCmd::CloseBrowser { browser_id, reply } => {
                    let browser =
                        COMPAT_UI_REG.with(|reg| reg.borrow().browsers.get(&browser_id).cloned());
                    if let Some(browser) = browser
                        && let Some(host) = browser.host()
                    {
                        host.close_browser(1);
                    }
                    let _ = reply.send(Ok(()));
                }
                CliUiCmd::ShutdownAll => {
                    let hosts: Vec<BrowserHost> = COMPAT_UI_REG.with(|reg| {
                        let mut r = reg.borrow_mut();
                        r.shutting_down = true;
                        r.registrations.clear();
                        r.browsers.values().filter_map(|b| b.host()).collect()
                    });
                    if hosts.is_empty() {
                        quit_message_loop();
                    } else {
                        for host in hosts {
                            host.close_browser(1);
                        }
                    }
                }
            }
        }
    }
}

fn post_cli_ui(cmd: CliUiCmd) {
    let mut task = RunCliUiCmd::new(Arc::new(Mutex::new(Some(cmd))));
    let _ = post_task(ThreadId::UI, Some(&mut task));
}

fn cdp_call_session(
    browser_id: i32,
    cdp: &Arc<Mutex<CdpBroker>>,
    session_id: Option<&str>,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<CdpReply> {
    let (tx, rx) = mpsc::channel();
    post_cli_ui(CliUiCmd::SendCdp {
        browser_id,
        cdp: Arc::clone(cdp),
        session_id: session_id.map(str::to_owned),
        method: method.to_owned(),
        params,
        reply: tx,
    });
    let reply_rx = rx
        .recv_timeout(timeout)
        .context("timed out queueing CDP call")??;
    reply_rx
        .recv_timeout(timeout)
        .with_context(|| format!("timed out waiting for CDP reply to {method}"))
}

fn cdp_call(
    browser_id: i32,
    cdp: &Arc<Mutex<CdpBroker>>,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<CdpReply> {
    cdp_call_session(browser_id, cdp, None, method, params, timeout)
}

fn cdp_eval_json(
    browser_id: i32,
    cdp: &Arc<Mutex<CdpBroker>>,
    expr: &str,
    timeout: Duration,
) -> Result<Value> {
    let reply = cdp_call(
        browser_id,
        cdp,
        "Runtime.evaluate",
        json!({
            "expression": expr,
            "returnByValue": true,
            "awaitPromise": true,
        }),
        timeout,
    )?;
    ensure!(reply.success, "Runtime.evaluate failed: {}", reply.payload);
    if let Some(exc) = reply.payload.get("exceptionDetails") {
        bail!("JS exception in Runtime.evaluate: {exc}");
    }
    Ok(reply
        .payload
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

#[derive(Clone, Debug)]
struct LocatedNode {
    key: A11yNodeKey,
    bounds: A11yRect,
}

fn find_nodes_by_role_and_name(
    snap: &A11yDocumentState,
    role: &A11yRole,
    expected_name: &str,
    include_subframes: bool,
) -> Vec<LocatedNode> {
    let doc = snap.document();
    let main_id = snap.main_tree_id();
    let mut matches = Vec::new();
    for (tree_id, tree) in snap.trees() {
        let is_subframe = main_id.is_some_and(|m| m != tree_id.as_str());
        if is_subframe && !include_subframes {
            continue;
        }
        for (&node_id, node) in &tree.nodes {
            if node.ignored || &node.role != role {
                continue;
            }
            let name_matches = node
                .name
                .as_deref()
                .is_some_and(|n| n.trim() == expected_name);
            if name_matches {
                let bounds = snap.resolve_bounds(tree_id, node_id);
                matches.push(LocatedNode {
                    key: A11yNodeKey::new(doc, tree_id.clone(), node_id),
                    bounds,
                });
            }
        }
    }
    matches
}

fn locate_unique_node(
    tab: &CliTabShared,
    role: &A11yRole,
    expected_name: &str,
    include_subframes: bool,
    timeout: Duration,
) -> Result<LocatedNode> {
    let deadline = Instant::now() + timeout;
    loop {
        let snap = tab.a11y.snapshot();
        let found = find_nodes_by_role_and_name(&snap, role, expected_name, include_subframes);
        if found.len() == 1 {
            return Ok(found.into_iter().next().unwrap());
        }
        if found.len() > 1 {
            bail!(
                "ambiguous locator role={role:?} name={expected_name:?}: {} matches",
                found.len()
            );
        }
        if Instant::now() >= deadline {
            bail!(
                "timed out locating role={role:?} name={expected_name:?} (nodes={}, trees={})",
                snap.node_count(),
                snap.trees().len()
            );
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn contains_ax_text(snap: &A11yDocumentState, needle: &str) -> bool {
    for tree in snap.trees().values() {
        for node in tree.nodes.values() {
            if node.name.as_deref().is_some_and(|s| s.contains(needle))
                || node.value.as_deref().is_some_and(|s| s.contains(needle))
            {
                return true;
            }
        }
    }
    false
}

fn dispatch_a11y_and_wait(
    tab: &Arc<CliTabShared>,
    request_id: u64,
    target: A11yNodeKey,
    action: A11yAction,
    timeout: Duration,
) -> Result<A11yActionOutcome> {
    let rx = tab.subscribe_updates();
    let (tx, ack_rx) = mpsc::channel();
    post_cli_ui(CliUiCmd::DispatchA11y {
        tab: Arc::clone(tab),
        request: A11yActionRequest {
            request_id,
            target,
            action,
        },
        reply: tx,
    });
    ack_rx
        .recv_timeout(timeout)
        .context("dispatch_a11y queue timed out")??;
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out awaiting A11yActionOutcome for request {request_id}");
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok((_doc, CliA11yEvent::ActionResult(outcome))) if outcome.request_id == request_id => {
                return Ok(outcome);
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                bail!("a11y update channel closed while waiting for request {request_id}")
            }
        }
    }
}

fn click_point_sync(browser_id: i32, bounds: A11yRect) -> Result<()> {
    let cx = bounds.x + bounds.width * 0.5;
    let cy = bounds.y + bounds.height * 0.5;
    let (tx, rx) = mpsc::channel();
    post_cli_ui(CliUiCmd::ClickPoint {
        browser_id,
        x: cx,
        y: cy,
        reply: tx,
    });
    rx.recv_timeout(Duration::from_secs(5))
        .context("click_point queue timed out")?
}

fn run_cli_visible(
    cli: &CompatCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let server = CompatHttpServer::start(&cli.fixtures_dir)?;
    let switches = CompatSwitches {
        disable_extensions: true,
        ozone_platform: cli.ozone_platform.clone(),
        disable_gpu: cli.disable_gpu,
        extra_switches: Vec::new(),
    };
    let guard = CompatCefGuard::initialize(main_args, switches, None)?;

    let cdp = Arc::new(Mutex::new(CdpBroker::default()));
    let main_tab = CliTabShared::new("main", CLI_VIEW_WIDTH, CLI_VIEW_HEIGHT, Arc::clone(&cdp));
    let popup_tab = CliTabShared::new(
        "popup",
        POPUP_VIEW_WIDTH,
        POPUP_VIEW_HEIGHT,
        Arc::clone(&cdp),
    );
    let popup_tracker = Arc::new(PopupTracker {
        on_before_popup_count: AtomicU64::new(0),
        last_target_url: Mutex::new(None),
        popup_tab: Arc::clone(&popup_tab),
    });

    let start_url = server.url("/cli-automation.html");
    let main_tab_w = Arc::clone(&main_tab);
    let popup_tab_w = Arc::clone(&popup_tab);
    let popup_tracker_w = Arc::clone(&popup_tracker);
    let cdp_w = Arc::clone(&cdp);
    let rv = runtime_version.to_owned();

    let (res_tx, res_rx) = mpsc::channel::<Result<Value>>();
    let worker = thread::Builder::new()
        .name("compat-cli-visible".into())
        .spawn(move || {
            let res = drive_cli_visible(
                &rv,
                &start_url,
                &main_tab_w,
                &popup_tab_w,
                &popup_tracker_w,
                &cdp_w,
            );
            post_cli_ui(CliUiCmd::ShutdownAll);
            let _ = res_tx.send(res);
        })
        .context("spawn cli-visible worker")?;

    run_message_loop();
    let _ = worker.join();
    guard.shutdown();

    res_rx
        .recv_timeout(Duration::from_secs(5))
        .context("cli-visible worker exited without result")?
}

fn cdp_ax_find_backend_node_id(
    browser_id: i32,
    cdp: &Arc<Mutex<CdpBroker>>,
    session_id: Option<&str>,
    frame_id: Option<&str>,
    expected_role: &str,
    expected_name: &str,
) -> Result<(Option<i64>, usize)> {
    let params = match frame_id {
        Some(fid) => json!({ "frameId": fid }),
        None => json!({}),
    };
    let reply = cdp_call_session(
        browser_id,
        cdp,
        session_id,
        "Accessibility.getFullAXTree",
        params,
        Duration::from_secs(5),
    )?;
    if !reply.success {
        return Ok((None, 0));
    }
    let nodes = reply
        .payload
        .get("nodes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let count = nodes.len();
    let found = nodes.iter().find_map(|n| {
        let role = n.pointer("/role/value").and_then(|v| v.as_str())?;
        let name = n.pointer("/name/value").and_then(|v| v.as_str())?;
        if role.eq_ignore_ascii_case(expected_role) && name.trim() == expected_name {
            n.get("backendDOMNodeId").and_then(|v| v.as_i64())
        } else {
            None
        }
    });
    Ok((found, count))
}

fn cdp_dom_set_value(
    browser_id: i32,
    cdp: &Arc<Mutex<CdpBroker>>,
    session_id: Option<&str>,
    backend_node_id: i64,
    value: &str,
) -> Result<bool> {
    let resolved = cdp_call_session(
        browser_id,
        cdp,
        session_id,
        "DOM.resolveNode",
        json!({ "backendNodeId": backend_node_id }),
        Duration::from_secs(5),
    )?;
    let Some(obj_id) = resolved
        .payload
        .pointer("/object/objectId")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
    else {
        return Ok(false);
    };
    let res = cdp_call_session(
        browser_id,
        cdp,
        session_id,
        "Runtime.callFunctionOn",
        json!({
            "objectId": obj_id,
            "functionDeclaration": "function(v){ this.focus(); this.value = v; this.dispatchEvent(new Event('input', {bubbles:true})); this.dispatchEvent(new Event('change', {bubbles:true})); return this.value; }",
            "arguments": [{ "value": value }],
            "returnByValue": true,
            "userGesture": true,
        }),
        Duration::from_secs(5),
    )?;
    let _ = cdp_call_session(
        browser_id,
        cdp,
        session_id,
        "Runtime.releaseObject",
        json!({ "objectId": obj_id }),
        Duration::from_secs(2),
    );
    Ok(res.success
        && res
            .payload
            .pointer("/result/value")
            .and_then(|v| v.as_str())
            == Some(value))
}

fn cdp_dom_click(
    browser_id: i32,
    cdp: &Arc<Mutex<CdpBroker>>,
    session_id: Option<&str>,
    backend_node_id: i64,
) -> Result<bool> {
    let resolved = cdp_call_session(
        browser_id,
        cdp,
        session_id,
        "DOM.resolveNode",
        json!({ "backendNodeId": backend_node_id }),
        Duration::from_secs(5),
    )?;
    let Some(obj_id) = resolved
        .payload
        .pointer("/object/objectId")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
    else {
        return Ok(false);
    };
    let res = cdp_call_session(
        browser_id,
        cdp,
        session_id,
        "Runtime.callFunctionOn",
        json!({
            "objectId": obj_id,
            "functionDeclaration": "function(){ if(!this || !this.isConnected) return false; this.focus(); this.click(); return true; }",
            "returnByValue": true,
            "userGesture": true,
        }),
        Duration::from_secs(5),
    )?;
    let _ = cdp_call_session(
        browser_id,
        cdp,
        session_id,
        "Runtime.releaseObject",
        json!({ "objectId": obj_id }),
        Duration::from_secs(2),
    );
    Ok(res.success
        && res
            .payload
            .pointer("/result/value")
            .and_then(|v| v.as_bool())
            == Some(true))
}

fn drive_cli_visible(
    runtime_version: &str,
    start_url: &str,
    main_tab: &Arc<CliTabShared>,
    popup_tab: &Arc<CliTabShared>,
    popup_tracker: &Arc<PopupTracker>,
    cdp: &Arc<Mutex<CdpBroker>>,
) -> Result<Value> {
    let load_rx = main_tab.subscribe_loads();
    let (popup_created_tx, popup_created_rx) = mpsc::channel::<i32>();
    let popup_load_rx = popup_tab.subscribe_loads();

    let (create_tx, create_rx) = mpsc::channel();
    post_cli_ui(CliUiCmd::CreateMain {
        tab: Arc::clone(main_tab),
        popup_tracker: Arc::clone(popup_tracker),
        popup_created_tx,
        url: start_url.to_owned(),
        reply: create_tx,
    });
    let main_bid = create_rx
        .recv_timeout(Duration::from_secs(15))
        .context("timed out creating main browser")??;

    // Wait for initial main-frame load commit
    let (doc1_id, loaded_url) = load_rx
        .recv_timeout(Duration::from_secs(15))
        .context("timed out waiting for cli-automation.html load")?;

    // Wait for visible OSR paint frame
    let paint_deadline = Instant::now() + Duration::from_secs(10);
    while main_tab.software_paints.load(Ordering::Relaxed) == 0 && Instant::now() < paint_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let initial_paints = main_tab.software_paints.load(Ordering::Relaxed);
    let initial_frame = main_tab.last_frame.lock().unwrap().clone();
    let visible_osr_painted = initial_paints > 0
        && initial_frame
            .as_ref()
            .is_some_and(|f| f.non_blank_pixels > 0);

    // 1. Capture generation-1 textbox key immediately if available before the 250ms rerender.
    let mut gen1_key_captured: Option<A11yNodeKey> = None;
    let gen1_probe_deadline = Instant::now() + Duration::from_millis(220);
    while Instant::now() < gen1_probe_deadline {
        let snap = main_tab.a11y.snapshot();
        let found =
            find_nodes_by_role_and_name(&snap, &A11yRole::TextField, "Reviewer Name", false);
        if let Some(first) = found.first() {
            let form_gen = cdp_eval_json(
                main_bid,
                cdp,
                "window.__formGeneration",
                Duration::from_secs(2),
            )
            .ok()
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
            if form_gen == 1 {
                gen1_key_captured = Some(first.key.clone());
                break;
            }
        }
        thread::sleep(Duration::from_millis(15));
    }

    // 2. Wait for 250ms async form rerender (`Form generation 2 ready`).
    let rerender_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = main_tab.a11y.snapshot();
        if contains_ax_text(&snap, "Form generation 2 ready") {
            break;
        }
        ensure!(
            Instant::now() < rerender_deadline,
            "timed out waiting for 250ms form rerender in AX tree"
        );
        thread::sleep(Duration::from_millis(25));
    }

    // Check stale node rejection on the pre-rerender generation-1 textbox key (if captured pre-250ms;
    // otherwise verify with a synthetic non-existent node id in the live tree as fallback note).
    let (stale_rerender_checked, stale_rerender_status) = if let Some(stale_key) = gen1_key_captured
    {
        let out = dispatch_a11y_and_wait(
            main_tab,
            10,
            stale_key,
            A11yAction::SetValue("ShouldNotApply".into()),
            Duration::from_secs(5),
        )?;
        let rejected = matches!(out.status, A11yActionStatus::StaleNode);
        (rejected, format!("{:?}", out.status))
    } else {
        // Trigger a deterministic live rerender to generation 3 to still prove StaleNode rejection!
        let gen2_node = locate_unique_node(
            main_tab,
            &A11yRole::TextField,
            "Reviewer Name",
            false,
            Duration::from_secs(5),
        )?;
        let _ = cdp_eval_json(main_bid, cdp, "mountForm(3); true", Duration::from_secs(3))?;
        let d3 = Instant::now() + Duration::from_secs(3);
        while !contains_ax_text(&main_tab.a11y.snapshot(), "Form generation 3 ready")
            && Instant::now() < d3
        {
            thread::sleep(Duration::from_millis(20));
        }
        let out = dispatch_a11y_and_wait(
            main_tab,
            10,
            gen2_node.key,
            A11yAction::SetValue("ShouldNotApply".into()),
            Duration::from_secs(5),
        )?;
        let rejected = matches!(out.status, A11yActionStatus::StaleNode);
        (rejected, format!("{:?}", out.status))
    };

    // 3. Verify all 5 ARIA role+name locators (heading, link, textbox, checkbox, button)
    let heading_node = locate_unique_node(
        main_tab,
        &A11yRole::Heading,
        "Phase 3 CLI Automation Fixture",
        false,
        Duration::from_secs(5),
    )?;
    let link_node = locate_unique_node(
        main_tab,
        &A11yRole::Link,
        "Continue To Next Document",
        false,
        Duration::from_secs(5),
    )?;
    let textbox_node = locate_unique_node(
        main_tab,
        &A11yRole::TextField,
        "Reviewer Name",
        false,
        Duration::from_secs(5),
    )?;
    let checkbox_node = locate_unique_node(
        main_tab,
        &A11yRole::CheckBox,
        "Approve Release",
        false,
        Duration::from_secs(5),
    )?;
    let submit_node = locate_unique_node(
        main_tab,
        &A11yRole::Button,
        "Submit Review",
        false,
        Duration::from_secs(5),
    )?;

    // Ambiguity check: two buttons named "Duplicate Action" must return 2 candidates
    let dup_candidates = find_nodes_by_role_and_name(
        &main_tab.a11y.snapshot(),
        &A11yRole::Button,
        "Duplicate Action",
        false,
    );
    let ambiguity_detected = dup_candidates.len() == 2;

    // 4. Fill the rerendered form using CEF's live A11yBridge reverse DOM actions
    let fill_out = dispatch_a11y_and_wait(
        main_tab,
        11,
        textbox_node.key.clone(),
        A11yAction::SetValue("Asahi Tester".into()),
        Duration::from_secs(5),
    )?;
    let check_out = dispatch_a11y_and_wait(
        main_tab,
        12,
        checkbox_node.key.clone(),
        A11yAction::Activate,
        Duration::from_secs(5),
    )?;
    let submit_out = dispatch_a11y_and_wait(
        main_tab,
        13,
        submit_node.key.clone(),
        A11yAction::Activate,
        Duration::from_secs(5),
    )?;

    let form_submission = cdp_eval_json(
        main_bid,
        cdp,
        "window.__lastSubmission",
        Duration::from_secs(5),
    )?;
    let form_ax_observed = {
        let d = Instant::now() + Duration::from_secs(3);
        loop {
            if contains_ax_text(
                &main_tab.a11y.snapshot(),
                "reviewer=Asahi Tester approved=true",
            ) {
                break true;
            }
            if Instant::now() >= d {
                break false;
            }
            thread::sleep(Duration::from_millis(25));
        }
    };
    let form_rerender_ok = fill_out.status == A11yActionStatus::Applied
        && check_out.status == A11yActionStatus::Applied
        && submit_out.status == A11yActionStatus::Applied
        && form_submission
            .get("generation")
            .and_then(|v| v.as_i64())
            .is_some_and(|g| g >= 2)
        && form_submission.get("reviewer").and_then(|v| v.as_str()) == Some("Asahi Tester")
        && form_submission.get("approved").and_then(|v| v.as_bool()) == Some(true)
        && form_ax_observed;

    // 5. Dynamic iframes: same-origin AND cross-origin (OOPIF on 127.0.0.2)
    // Enable flattened CDP target auto-attach so cross-origin OOPIF frames receive sessionIds.
    let auto_attach_reply = cdp_call(
        main_bid,
        cdp,
        "Target.setAutoAttach",
        json!({
            "autoAttach": true,
            "waitForDebuggerOnStart": false,
            "flatten": true,
        }),
        Duration::from_secs(5),
    )?;

    // Wait for dynamic iframes (`t=150ms`) to mount and load in `Page.getFrameTree` + OOPIF target.
    let frames_deadline = Instant::now() + Duration::from_secs(6);
    let mut same_frame_cdp_id: Option<String> = None;
    let mut cross_frame_cdp_id: Option<String> = None;
    let mut cross_oopif_session_id: Option<String> = None;
    while Instant::now() < frames_deadline {
        let ft = cdp_call(
            main_bid,
            cdp,
            "Page.getFrameTree",
            json!({}),
            Duration::from_secs(3),
        )?;
        let child_frames = ft
            .payload
            .pointer("/frameTree/childFrames")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for cf in &child_frames {
            let fid = cf
                .pointer("/frame/id")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let furl = cf
                .pointer("/frame/url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if furl.contains("origin=same") {
                same_frame_cdp_id = fid;
            } else if furl.contains("origin=cross") {
                cross_frame_cdp_id = fid;
            }
        }
        cross_oopif_session_id = cdp.lock().unwrap().attached_targets.iter().find_map(|t| {
            if t.target_type == "iframe" && t.url.contains("origin=cross") {
                Some(t.session_id.clone())
            } else {
                None
            }
        });
        if same_frame_cdp_id.is_some() && cross_oopif_session_id.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }

    // Record honestly what CEF 158's `OnAccessibilityTreeChange` (`A11yDocumentState`) exposes for dynamic iframes!
    let a11y_snap_for_iframes = main_tab.a11y.snapshot();
    let cef_a11y_tree_count = a11y_snap_for_iframes.trees().len();
    let cef_a11y_iframe_nodes: Vec<Value> = a11y_snap_for_iframes
        .trees()
        .values()
        .flat_map(|t| t.nodes.values())
        .filter(|n| n.role == A11yRole::Iframe)
        .map(|n| {
            json!({
                "id": n.id,
                "name": n.name,
                "child_tree_id": n.child_tree_id,
                "bounds": n.bounds,
            })
        })
        .collect();

    // 5a. Same-origin dynamic iframe: locate textbox & button by ARIA role+name via frame-scoped CDP AX tree
    let mut same_origin_ax_nodes = 0usize;
    let mut same_origin_fill_ok = false;
    let mut same_origin_click_ok = false;
    if let Some(ref fid) = same_frame_cdp_id {
        let same_ax_deadline = Instant::now() + Duration::from_secs(5);
        let mut note_bid = None;
        let mut btn_bid = None;
        while Instant::now() < same_ax_deadline {
            let (n_id, n_cnt) = cdp_ax_find_backend_node_id(
                main_bid,
                cdp,
                None,
                Some(fid),
                "textbox",
                "Same Origin Note",
            )?;
            let (b_id, _) = cdp_ax_find_backend_node_id(
                main_bid,
                cdp,
                None,
                Some(fid),
                "button",
                "Confirm Same Origin",
            )?;
            same_origin_ax_nodes = n_cnt;
            if n_id.is_some() && b_id.is_some() {
                note_bid = n_id;
                btn_bid = b_id;
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        if let Some(nid) = note_bid {
            same_origin_fill_ok = cdp_dom_set_value(main_bid, cdp, None, nid, "same-cdp-edited")?;
        }
        if let Some(bid_dom) = btn_bid {
            same_origin_click_ok = cdp_dom_click(main_bid, cdp, None, bid_dom)?;
        }
    }

    // 5b. Cross-origin dynamic iframe (OOPIF): first test main-target CDP (expected to require OOPIF session),
    // then locate textbox & button by ARIA role+name over the flattened OOPIF `sessionId`!
    let cross_origin_main_cdp_ax = if let Some(ref fid) = cross_frame_cdp_id {
        let rep = cdp_call(
            main_bid,
            cdp,
            "Accessibility.getFullAXTree",
            json!({ "frameId": fid }),
            Duration::from_secs(5),
        )?;
        json!({
            "success": rep.success,
            "node_count": rep.payload.get("nodes").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0),
            "error": if rep.success { Value::Null } else { rep.payload.get("message").cloned().unwrap_or(rep.payload) },
        })
    } else {
        json!({ "success": false, "error": "cross-origin frameId absent from Page.getFrameTree" })
    };

    let mut cross_origin_ax_nodes = 0usize;
    let mut cross_origin_fill_ok = false;
    let mut cross_origin_click_ok = false;
    if let Some(ref sid) = cross_oopif_session_id {
        let cross_ax_deadline = Instant::now() + Duration::from_secs(5);
        let mut note_bid = None;
        let mut btn_bid = None;
        while Instant::now() < cross_ax_deadline {
            let (n_id, n_cnt) = cdp_ax_find_backend_node_id(
                main_bid,
                cdp,
                Some(sid),
                None,
                "textbox",
                "Cross Origin Note",
            )?;
            let (b_id, _) = cdp_ax_find_backend_node_id(
                main_bid,
                cdp,
                Some(sid),
                None,
                "button",
                "Confirm Cross Origin",
            )?;
            cross_origin_ax_nodes = n_cnt;
            if n_id.is_some() && b_id.is_some() {
                note_bid = n_id;
                btn_bid = b_id;
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
        if let Some(nid) = note_bid {
            cross_origin_fill_ok =
                cdp_dom_set_value(main_bid, cdp, Some(sid), nid, "cross-oopif-edited")?;
        }
        if let Some(bid_dom) = btn_bid {
            cross_origin_click_ok = cdp_dom_click(main_bid, cdp, Some(sid), bid_dom)?;
        }
    }

    let iframe_deadline = Instant::now() + Duration::from_secs(5);
    let (mut same_clicks, mut same_note_val, mut cross_clicks, mut cross_note_val) =
        (0i64, String::new(), 0i64, String::new());
    while Instant::now() < iframe_deadline {
        let st = cdp_eval_json(
            main_bid,
            cdp,
            "({ same: window.__sameOriginFrameClicks, sameNote: window.__sameOriginFrameNote, cross: window.__crossOriginFrameClicks, crossNote: window.__crossOriginFrameNote })",
            Duration::from_secs(3),
        )?;
        same_clicks = st.get("same").and_then(|v| v.as_i64()).unwrap_or(0);
        same_note_val = st
            .get("sameNote")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        cross_clicks = st.get("cross").and_then(|v| v.as_i64()).unwrap_or(0);
        cross_note_val = st
            .get("crossNote")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        if same_clicks >= 1 && cross_clicks >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    let iframes_ok = same_origin_fill_ok
        && same_origin_click_ok
        && same_clicks >= 1
        && same_note_val == "same-cdp-edited"
        && cross_origin_fill_ok
        && cross_origin_click_ok
        && cross_clicks >= 1
        && cross_note_val == "cross-oopif-edited";

    // 6. Spawned popup (`window.open` -> real second OSR browser with `window.opener`)
    let open_popup_btn = locate_unique_node(
        main_tab,
        &A11yRole::Button,
        "Open Review Popup",
        false,
        Duration::from_secs(5),
    )?;
    click_point_sync(main_bid, open_popup_btn.bounds)?;

    let popup_bid = popup_created_rx
        .recv_timeout(Duration::from_secs(8))
        .context("timed out waiting for window.open popup browser creation")?;
    let (_popup_doc, popup_url) = popup_load_rx
        .recv_timeout(Duration::from_secs(8))
        .context("timed out waiting for popup.html load")?;

    let popup_heading = locate_unique_node(
        popup_tab,
        &A11yRole::Heading,
        "Review Popup",
        false,
        Duration::from_secs(5),
    )?;
    let popup_approve_btn = locate_unique_node(
        popup_tab,
        &A11yRole::Button,
        "Approve From Popup",
        false,
        Duration::from_secs(5),
    )?;
    let popup_act_out = dispatch_a11y_and_wait(
        popup_tab,
        21,
        popup_approve_btn.key.clone(),
        A11yAction::Activate,
        Duration::from_secs(5),
    )?;

    let popup_token_deadline = Instant::now() + Duration::from_secs(5);
    let mut popup_token: Option<String> = None;
    while Instant::now() < popup_token_deadline {
        let val = cdp_eval_json(
            main_bid,
            cdp,
            "window.__popupApprovedToken",
            Duration::from_secs(3),
        )?;
        if let Some(s) = val.as_str() {
            popup_token = Some(s.to_owned());
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let popup_paints = popup_tab.software_paints.load(Ordering::Relaxed);

    // Close popup cleanly and verify on_before_close fired
    let (popup_close_tx, popup_close_rx) = mpsc::channel();
    *popup_tab.close_notify.lock().unwrap() = Some(popup_close_tx);
    let (close_q_tx, close_q_rx) = mpsc::channel();
    post_cli_ui(CliUiCmd::CloseBrowser {
        browser_id: popup_bid,
        reply: close_q_tx,
    });
    let _ = close_q_rx.recv_timeout(Duration::from_secs(3));
    let popup_closed_cleanly = popup_close_rx.recv_timeout(Duration::from_secs(5)).is_ok();
    let popup_ok = popup_tracker.on_before_popup_count.load(Ordering::Relaxed) >= 1
        && popup_act_out.status == A11yActionStatus::Applied
        && popup_token.as_deref() == Some("popup-ok-158")
        && popup_closed_cleanly;

    // 7. Observed DOM mutation wait (subscribe BEFORE triggering)
    let async_btn = locate_unique_node(
        main_tab,
        &A11yRole::Button,
        "Trigger Async Update",
        false,
        Duration::from_secs(5),
    )?;
    let async_updates_rx = main_tab.subscribe_updates();
    let async_started = Instant::now();
    let async_click_out = dispatch_a11y_and_wait(
        main_tab,
        31,
        async_btn.key.clone(),
        A11yAction::Activate,
        Duration::from_secs(5),
    )?;
    let async_deadline = Instant::now() + Duration::from_secs(5);
    let mut observed_mutation_ms: Option<u64> = None;
    while Instant::now() < async_deadline {
        if contains_ax_text(&main_tab.a11y.snapshot(), "Async mutation observed") {
            observed_mutation_ms = Some(async_started.elapsed().as_millis() as u64);
            break;
        }
        let _ = async_updates_rx.recv_timeout(Duration::from_millis(40));
    }
    let async_dom_ready =
        cdp_eval_json(main_bid, cdp, "window.__asyncReady", Duration::from_secs(3))?
            .as_bool()
            .unwrap_or(false);
    let observed_wait_ok = async_click_out.status == A11yActionStatus::Applied
        && observed_mutation_ms.is_some()
        && async_dom_ready;

    // 8. Mid-flight cancellable wait (verify zero post-cancel mutations or deliveries)
    let slow_btn = locate_unique_node(
        main_tab,
        &A11yRole::Button,
        "Start Slow Job",
        false,
        Duration::from_secs(5),
    )?;
    let sentinel_btn = locate_unique_node(
        main_tab,
        &A11yRole::Button,
        "Post Cancel Sentinel",
        false,
        Duration::from_secs(5),
    )?;
    let slow_updates_rx = main_tab.subscribe_updates();
    let slow_start_out = dispatch_a11y_and_wait(
        main_tab,
        41,
        slow_btn.key.clone(),
        A11yAction::Activate,
        Duration::from_secs(5),
    )?;

    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_w = Arc::clone(&cancelled);
    let deliveries_after_cancel = Arc::new(AtomicU64::new(0));
    let deliveries_w = Arc::clone(&deliveries_after_cancel);
    let tab_for_wait = Arc::clone(main_tab);
    let sentinel_key_for_wait = sentinel_btn.key.clone();
    let (wait_done_tx, wait_done_rx) = mpsc::channel::<(&'static str, Instant)>();

    let wait_thread = thread::Builder::new()
        .name("compat-cancellable-wait".into())
        .spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if cancelled_w.load(Ordering::Acquire) {
                    let _ = wait_done_tx.send(("cancelled", Instant::now()));
                    return;
                }
                if contains_ax_text(&tab_for_wait.a11y.snapshot(), "Slow job completed") {
                    if cancelled_w.load(Ordering::Acquire) {
                        deliveries_w.fetch_add(1, Ordering::Relaxed);
                        let _ = wait_done_tx.send(("late_after_cancel", Instant::now()));
                        return;
                    }
                    // Follow-up mutation that MUST NOT execute once cancelled
                    let _ = dispatch_a11y_and_wait(
                        &tab_for_wait,
                        42,
                        sentinel_key_for_wait,
                        A11yAction::Activate,
                        Duration::from_secs(2),
                    );
                    deliveries_w.fetch_add(1, Ordering::Relaxed);
                    let _ = wait_done_tx.send(("matched", Instant::now()));
                    return;
                }
                let _ = slow_updates_rx.recv_timeout(Duration::from_millis(15));
            }
            let _ = wait_done_tx.send(("timeout", Instant::now()));
        })
        .context("spawn cancellable wait thread")?;

    // Cancel mid-flight at 300ms (page slow timer fires at 1500ms)
    thread::sleep(Duration::from_millis(300));
    let cancel_issued = Instant::now();
    cancelled.store(true, Ordering::Release);
    let (wait_outcome, wait_ended_at) = wait_done_rx
        .recv_timeout(Duration::from_secs(2))
        .context("cancellable wait did not return promptly")?;
    let cancel_ack_ms = wait_ended_at
        .saturating_duration_since(cancel_issued)
        .as_millis() as u64;
    let _ = wait_thread.join();

    // Wait past the 1500ms page timer to prove zero delayed deliveries or mutations occur
    thread::sleep(Duration::from_millis(1400));
    let slow_state = cdp_eval_json(
        main_bid,
        cdp,
        "({ done: window.__slowJobDone, postCancelMutations: window.__postCancelMutationCount })",
        Duration::from_secs(3),
    )?;
    let slow_job_completed_later = slow_state.get("done").and_then(|v| v.as_bool()) == Some(true);
    let post_cancel_mutations = slow_state
        .get("postCancelMutations")
        .and_then(|v| v.as_u64())
        .unwrap_or(999);
    let post_cancel_deliveries = deliveries_after_cancel.load(Ordering::Relaxed);
    let cancellable_wait_ok = slow_start_out.status == A11yActionStatus::Applied
        && wait_outcome == "cancelled"
        && cancel_ack_ms < 100
        && post_cancel_deliveries == 0
        && post_cancel_mutations == 0
        && slow_job_completed_later;

    // 9. Stale document-reference rejection after navigation
    let saved_doc1_key = submit_node.key.clone();
    let nav_click_out = dispatch_a11y_and_wait(
        main_tab,
        51,
        link_node.key.clone(),
        A11yAction::Activate,
        Duration::from_secs(5),
    )?;
    let (doc2_id, doc2_url) = load_rx
        .recv_timeout(Duration::from_secs(10))
        .context("timed out waiting for navigated.html commit")?;
    let doc2_heading = locate_unique_node(
        main_tab,
        &A11yRole::Heading,
        "Navigated Destination",
        false,
        Duration::from_secs(5),
    )?;
    let stale_doc_out = dispatch_a11y_and_wait(
        main_tab,
        52,
        saved_doc1_key.clone(),
        A11yAction::Activate,
        Duration::from_secs(5),
    )?;
    let doc2_mutations = cdp_eval_json(
        main_bid,
        cdp,
        "window.__doc2Mutations",
        Duration::from_secs(3),
    )?
    .as_u64()
    .unwrap_or(999);
    let stale_doc_rejected_ok = nav_click_out.status == A11yActionStatus::Applied
        && doc2_id > doc1_id
        && stale_doc_out.status
            == A11yActionStatus::StaleDocument {
                active_document: doc2_id,
            }
        && doc2_mutations == 0;

    let all_ok = visible_osr_painted
        && stale_rerender_checked
        && ambiguity_detected
        && form_rerender_ok
        && iframes_ok
        && popup_ok
        && observed_wait_ok
        && cancellable_wait_ok
        && stale_doc_rejected_ok;

    Ok(json!({
        "probe": "cli-visible",
        "issues": ["BWB-1451", "BWB-1452", "BWB-1453"],
        "runtime_version": runtime_version,
        "ok": all_ok,
        "visible_osr": {
            "loaded_url": loaded_url,
            "initial_paints": initial_paints,
            "frame": initial_frame.map(|f| json!({
                "width": f.width,
                "height": f.height,
                "non_blank_sampled_pixels": f.non_blank_pixels,
                "checksum_hex": format!("{:016x}", f.checksum),
            })),
            "painted_ok": visible_osr_painted,
        },
        "aria_role_locators": {
            "heading_found": heading_node.key.node_id,
            "link_found": link_node.key.node_id,
            "textbox_found": textbox_node.key.node_id,
            "checkbox_found": checkbox_node.key.node_id,
            "button_found": submit_node.key.node_id,
            "ambiguity_duplicate_action_count": dup_candidates.len(),
            "ambiguity_detected": ambiguity_detected,
        },
        "rerendered_form": {
            "stale_pre_rerender_node_rejected": stale_rerender_checked,
            "stale_pre_rerender_status": stale_rerender_status,
            "set_value_status": format!("{:?}", fill_out.status),
            "checkbox_activate_status": format!("{:?}", check_out.status),
            "submit_activate_status": format!("{:?}", submit_out.status),
            "dom_submission": form_submission,
            "ax_status_observed": form_ax_observed,
            "ok": form_rerender_ok,
        },
        "dynamic_iframes": {
            "cef_a11y_tree_count": cef_a11y_tree_count,
            "cef_a11y_iframe_nodes": cef_a11y_iframe_nodes,
            "cdp_target_set_auto_attach_ok": auto_attach_reply.success,
            "same_origin": {
                "cdp_frame_id": same_frame_cdp_id,
                "cdp_ax_node_count": same_origin_ax_nodes,
                "cdp_ax_fill_ok": same_origin_fill_ok,
                "cdp_ax_click_ok": same_origin_click_ok,
                "postmessage_clicks_received": same_clicks,
                "postmessage_note_received": same_note_val,
            },
            "cross_origin_oopif": {
                "cdp_frame_id": cross_frame_cdp_id,
                "oopif_session_attached": cross_oopif_session_id.is_some(),
                "main_target_cdp_frame_ax": cross_origin_main_cdp_ax,
                "oopif_session_ax_node_count": cross_origin_ax_nodes,
                "oopif_session_ax_fill_ok": cross_origin_fill_ok,
                "oopif_session_ax_click_ok": cross_origin_click_ok,
                "postmessage_clicks_received": cross_clicks,
                "postmessage_note_received": cross_note_val,
            },
            "ok": iframes_ok,
        },
        "popup": {
            "on_before_popup_count": popup_tracker.on_before_popup_count.load(Ordering::Relaxed),
            "intercepted_url": popup_tracker.last_target_url.lock().unwrap().clone(),
            "popup_loaded_url": popup_url,
            "popup_osr_paints": popup_paints,
            "popup_heading_node_id": popup_heading.key.node_id,
            "popup_approve_status": format!("{:?}", popup_act_out.status),
            "opener_received_token": popup_token,
            "popup_closed_cleanly": popup_closed_cleanly,
            "ok": popup_ok,
        },
        "observed_wait": {
            "trigger_status": format!("{:?}", async_click_out.status),
            "observed_mutation_ms": observed_mutation_ms,
            "dom_async_ready": async_dom_ready,
            "ok": observed_wait_ok,
        },
        "cancellable_wait": {
            "start_status": format!("{:?}", slow_start_out.status),
            "wait_outcome": wait_outcome,
            "cancel_ack_ms": cancel_ack_ms,
            "deliveries_after_cancel": post_cancel_deliveries,
            "post_cancel_mutations": post_cancel_mutations,
            "slow_job_completed_later_in_page": slow_job_completed_later,
            "ok": cancellable_wait_ok,
        },
        "stale_document_rejection": {
            "doc1_id": doc1_id,
            "doc2_id": doc2_id,
            "doc2_url": doc2_url,
            "doc2_heading_node_id": doc2_heading.key.node_id,
            "stale_action_status": format!("{:?}", stale_doc_out.status),
            "doc2_mutations_after_stale_action": doc2_mutations,
            "ok": stale_doc_rejected_ok,
        }
    }))
}

// ============================================================================
// CASE 2: `confined-worker` (BWB-1454 / BWB-1455)
// ============================================================================

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WorkerToParent {
    Ready {
        worker_pid: u32,
        root_cache_path: String,
        cgroup_path: Option<String>,
        dbus_env_before_cef_init: Option<String>,
        dbus_env_after_cef_init: Option<String>,
        extensions_visible: bool,
    },
    OwnedFrame {
        seq: u64,
        width: u32,
        height: u32,
        byte_len: usize,
        checksum: u64,
        center_bgra: [u8; 4],
    },
    StateSnapshot {
        tag: String,
        click_count: i64,
        focus_count: i64,
        blur_count: i64,
        frame_tick: i64,
        extensions_visible: bool,
        url: String,
    },
    FileBlocked {
        url: String,
        blocked: bool,
    },
    RevokeAck {
        frames_sent_before_revoke: u64,
    },
    InputRejectedAfterRevoke {
        kind: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ParentToWorker {
    SetFocus { focused: bool },
    ClickAt { x: f32, y: f32 },
    QueryState { tag: String },
    AttemptBlockedFileNav { url: String },
    Revoke,
}

fn write_sock_msg(stream: &mut UnixStream, msg: &impl Serialize, extra_bytes: &[u8]) -> Result<()> {
    let header = serde_json::to_vec(msg)?;
    let hdr_len = (header.len() as u32).to_le_bytes();
    let payload_len = (extra_bytes.len() as u32).to_le_bytes();
    stream.write_all(&hdr_len)?;
    stream.write_all(&payload_len)?;
    stream.write_all(&header)?;
    if !extra_bytes.is_empty() {
        stream.write_all(extra_bytes)?;
    }
    stream.flush()?;
    Ok(())
}

fn read_sock_msg<T: for<'de> Deserialize<'de>>(stream: &mut UnixStream) -> Result<(T, Vec<u8>)> {
    let mut lens = [0u8; 8];
    stream.read_exact(&mut lens)?;
    let hdr_len = u32::from_le_bytes(lens[0..4].try_into().unwrap()) as usize;
    let payload_len = u32::from_le_bytes(lens[4..8].try_into().unwrap()) as usize;
    ensure!(hdr_len <= 1024 * 1024, "socket header too large: {hdr_len}");
    ensure!(
        payload_len <= 16 * 1024 * 1024,
        "socket payload too large: {payload_len}"
    );
    let mut hdr = vec![0u8; hdr_len];
    stream.read_exact(&mut hdr)?;
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        stream.read_exact(&mut payload)?;
    }
    let msg: T = serde_json::from_slice(&hdr)?;
    Ok((msg, payload))
}

fn read_proc_cgroup(pid: u32) -> Option<String> {
    let raw = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("0::") {
            return Some(rest.to_owned());
        }
    }
    raw.lines().next().map(ToOwned::to_owned)
}

fn scan_tree_for_path_and_dbus(pids: &[u32], forbidden_path: &Path) -> (usize, Vec<String>) {
    let forbidden = forbidden_path.to_string_lossy();
    let mut forbidden_refs = 0usize;
    let mut dbus_vals = Vec::new();
    for &pid in pids {
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        if let Ok(cwd) = fs::read_link(proc_dir.join("cwd"))
            && cwd.to_string_lossy().contains(forbidden.as_ref())
        {
            forbidden_refs += 1;
        }
        if let Ok(fds) = fs::read_dir(proc_dir.join("fd")) {
            for entry in fds.flatten() {
                if let Ok(target) = fs::read_link(entry.path())
                    && target.to_string_lossy().contains(forbidden.as_ref())
                {
                    forbidden_refs += 1;
                }
            }
        }
        if let Ok(maps) = fs::read_to_string(proc_dir.join("maps"))
            && maps.contains(forbidden.as_ref())
        {
            forbidden_refs += 1;
        }
        if let Ok(env_bytes) = fs::read(proc_dir.join("environ")) {
            for kv in env_bytes.split(|&b| b == 0) {
                let s = String::from_utf8_lossy(kv);
                if s.contains(forbidden.as_ref()) {
                    forbidden_refs += 1;
                }
                if let Some(val) = s.strip_prefix("DBUS_SESSION_BUS_ADDRESS=") {
                    dbus_vals.push(val.to_owned());
                }
            }
        }
    }
    (forbidden_refs, dbus_vals)
}

fn find_pids_in_cgroup(cgroup_substr: &str) -> Vec<u32> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if let Some(cg) = read_proc_cgroup(pid)
            && cg.contains(cgroup_substr)
        {
            found.push(pid);
        }
    }
    found
}

fn systemd_run_available() -> bool {
    Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--", "/bin/true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn run_confined_worker_coordinator(cli: &CompatCli, runtime_version: &str) -> Result<Value> {
    let exe = env::current_exe().context("cannot determine omasium-cef path")?;
    let server = CompatHttpServer::start(&cli.fixtures_dir)?;
    let has_systemd = systemd_run_available();
    ensure!(
        has_systemd,
        "systemd-run --user --scope is required for confined-worker probe"
    );

    let harness_dir = tempfile::Builder::new()
        .prefix("om-cw-")
        .tempdir_in("/tmp")?;
    let human_profile_dir = harness_dir.path().join("dummy-human-profile");
    let worker_home_dir = harness_dir.path().join("worker-disposable-home");
    fs::create_dir_all(&human_profile_dir)?;
    fs::create_dir_all(&worker_home_dir)?;
    fs::set_permissions(&human_profile_dir, fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(&worker_home_dir, fs::Permissions::from_mode(0o700))?;

    let secret_file = human_profile_dir.join("human-secret.txt");
    let secret_payload = b"OMASIUM-DUMMY-HUMAN-PROFILE-SECRET-DO-NOT-ACCESS\n";
    fs::write(&secret_file, secret_payload)?;
    fs::set_permissions(&secret_file, fs::Permissions::from_mode(0o600))?;
    let secret_mtime_before = fs::metadata(&secret_file)?.modified()?;

    let sock_path = harness_dir.path().join("worker-frames.sock");
    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;

    let scope_unit = format!("omasium-compat-worker-{}.scope", std::process::id());
    let worker_url = server.url("/worker-frame.html");

    let has_wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let mut cmd = Command::new("systemd-run");
    cmd.args([
        "--user",
        "--scope",
        "--quiet",
        &format!("--unit={scope_unit}"),
        "-p",
        "MemoryAccounting=yes",
        "-p",
        "TasksMax=256",
        "--",
        "env",
        "-u",
        "DBUS_SESSION_BUS_ADDRESS",
    ]);
    cmd.arg(&exe);
    cmd.args([
        "--probe-compat",
        "confined-worker-child",
        "--disable-extensions",
        &format!("--worker-socket={}", sock_path.display()),
        &format!("--worker-url={worker_url}"),
        &format!("--human-sentinel-dir={}", human_profile_dir.display()),
    ]);
    if let Some(ref ozone) = cli.ozone_platform {
        if ozone == "wayland" {
            omasium::apply_wayland_cef_gpu_env(&mut cmd);
        }
        cmd.arg(format!("--ozone-platform={ozone}"));
    } else if has_wayland {
        omasium::apply_wayland_cef_gpu_env(&mut cmd);
        cmd.arg("--ozone-platform=wayland");
    } else {
        cmd.arg("--ozone-platform=headless");
        cmd.arg("--disable-gpu");
    }
    if cli.disable_gpu {
        cmd.arg("--disable-gpu");
    }
    cmd.env("HOME", &worker_home_dir)
        .env("TMPDIR", &worker_home_dir)
        .env("XDG_CONFIG_HOME", worker_home_dir.join("config"))
        .env("XDG_CACHE_HOME", worker_home_dir.join("cache"))
        .env("XDG_DATA_HOME", worker_home_dir.join("data"))
        .env("XDG_STATE_HOME", worker_home_dir.join("state"))
        .env("LANGUAGE", "en_US")
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().context("failed to spawn confined worker")?;

    // Accept worker connection over private Unix socket
    listener.set_nonblocking(true)?;
    let accept_deadline = Instant::now() + Duration::from_secs(20);
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.try_wait()? {
                    bail!("confined worker exited early with {status}");
                }
                ensure!(
                    Instant::now() < accept_deadline,
                    "timed out waiting for confined worker socket connection"
                );
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.into()),
        }
    };
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let mut worker_pid: u32 = 0;
    let mut worker_root_cache = String::new();
    let mut worker_reported_cgroup: Option<String> = None;
    let mut worker_dbus_before_cef: Option<String> = Some("unreported".into());
    let mut worker_dbus_after_cef: Option<String> = Some("unreported".into());
    let mut worker_extensions_visible = true;

    let mut frames_before_revoke = 0u64;
    let mut owned_frame_checksums: Vec<u64> = Vec::new();
    let mut first_frame_dims = [0u32, 0u32];
    let mut last_owned_frame_bytes_ok = false;

    // Wait for Ready + at least 5 live owned BGRA frames streamed across the private socket
    let stream_deadline = Instant::now() + Duration::from_secs(15);
    while (worker_pid == 0 || frames_before_revoke < 5) && Instant::now() < stream_deadline {
        let (msg, bytes) = read_sock_msg::<WorkerToParent>(&mut stream)?;
        match msg {
            WorkerToParent::Ready {
                worker_pid: pid,
                root_cache_path,
                cgroup_path,
                dbus_env_before_cef_init,
                dbus_env_after_cef_init,
                extensions_visible,
            } => {
                worker_pid = pid;
                worker_root_cache = root_cache_path;
                worker_reported_cgroup = cgroup_path;
                worker_dbus_before_cef = dbus_env_before_cef_init;
                worker_dbus_after_cef = dbus_env_after_cef_init;
                worker_extensions_visible = extensions_visible;
            }
            WorkerToParent::OwnedFrame {
                width,
                height,
                byte_len,
                checksum,
                ..
            } => {
                let expected_len = (width as usize) * (height as usize) * 4;
                let hash_matches = bytes.len() == byte_len
                    && bytes.len() == expected_len
                    && fnv1a_64(&bytes) == checksum;
                if hash_matches {
                    frames_before_revoke += 1;
                    first_frame_dims = [width, height];
                    if !owned_frame_checksums.contains(&checksum) {
                        owned_frame_checksums.push(checksum);
                    }
                    last_owned_frame_bytes_ok = true;
                }
            }
            _ => {}
        }
    }
    ensure!(worker_pid > 0, "confined worker never reported Ready");

    // Helper to send a command and wait for a specific WorkerToParent response while counting frames
    let send_and_await = |stream: &mut UnixStream,
                          cmd: &ParentToWorker,
                          frames: &mut u64,
                          want: fn(&WorkerToParent) -> bool|
     -> Result<WorkerToParent> {
        write_sock_msg(stream, cmd, &[])?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            let (msg, _) = read_sock_msg::<WorkerToParent>(stream)?;
            if let WorkerToParent::OwnedFrame { .. } = msg {
                *frames += 1;
                continue;
            }
            if want(&msg) {
                return Ok(msg);
            }
        }
        bail!("timed out awaiting worker response")
    };

    // Exercise desktop-controlled focus changes + routed click input + blocked file:// navigation
    write_sock_msg(
        &mut stream,
        &ParentToWorker::SetFocus { focused: true },
        &[],
    )?;
    thread::sleep(Duration::from_millis(80));
    write_sock_msg(
        &mut stream,
        &ParentToWorker::SetFocus { focused: false },
        &[],
    )?;
    thread::sleep(Duration::from_millis(80));
    write_sock_msg(
        &mut stream,
        &ParentToWorker::SetFocus { focused: true },
        &[],
    )?;
    thread::sleep(Duration::from_millis(80));
    write_sock_msg(
        &mut stream,
        &ParentToWorker::ClickAt { x: 160.0, y: 80.0 },
        &[],
    )?;
    thread::sleep(Duration::from_millis(120));

    let state_after_input = send_and_await(
        &mut stream,
        &ParentToWorker::QueryState {
            tag: "after_input".into(),
        },
        &mut frames_before_revoke,
        |m| matches!(m, WorkerToParent::StateSnapshot { tag, .. } if tag == "after_input"),
    )?;

    let blocked_url = format!("file://{}", secret_file.display());
    let file_block_reply = send_and_await(
        &mut stream,
        &ParentToWorker::AttemptBlockedFileNav {
            url: blocked_url.clone(),
        },
        &mut frames_before_revoke,
        |m| matches!(m, WorkerToParent::FileBlocked { .. }),
    )?;
    let file_nav_blocked = matches!(
        file_block_reply,
        WorkerToParent::FileBlocked { blocked: true, .. }
    );

    // Capture full live process-tree & cgroup isolation audit BEFORE revocation!
    let full_snap = ram_telemetry::collect_snapshot(worker_pid, None);
    let tree = full_snap.process_tree;
    let cgroup = full_snap.cgroup;
    let pids: Vec<u32> = tree.processes.iter().map(|p| p.pid).collect();
    let (human_profile_proc_refs, dbus_env_vals_in_tree) =
        scan_tree_for_path_and_dbus(&pids, &human_profile_dir);
    let dbus_stripped_at_launch = worker_dbus_before_cef.is_none();
    let dbus_non_disabled_hits = dbus_env_vals_in_tree
        .iter()
        .filter(|v| !v.is_empty() && v.as_str() != "disabled:")
        .count();

    let renderers: Vec<_> = tree
        .processes
        .iter()
        .filter(|p| p.role == ProcessRole::Renderer)
        .collect();
    let all_renderers_sandboxed =
        !renderers.is_empty() && renderers.iter().all(|p| p.sandbox.is_sandboxed_renderer());
    let all_in_single_cgroup = tree.all_in_single_cgroup
        && tree.distinct_cgroups.len() == 1
        && tree.distinct_cgroups[0].contains(&scope_unit);
    let root_cache_isolated = worker_root_cache
        .starts_with(worker_home_dir.to_string_lossy().as_ref())
        && !worker_root_cache.contains("dummy-human-profile");

    // Immediate revocation & post-revocation cutoff proof!
    let revoke_started = Instant::now();
    write_sock_msg(&mut stream, &ParentToWorker::Revoke, &[])?;
    // Immediately attempt post-revocation input to prove worker rejects/ignores it
    let _ = write_sock_msg(
        &mut stream,
        &ParentToWorker::ClickAt { x: 160.0, y: 80.0 },
        &[],
    );
    let _ = write_sock_msg(
        &mut stream,
        &ParentToWorker::SetFocus { focused: false },
        &[],
    );

    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    let mut revoke_ack_received = false;
    let mut frames_after_revoke = 0u64;
    let mut inputs_rejected_after_revoke = 0u64;
    let drain_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < drain_deadline {
        match read_sock_msg::<WorkerToParent>(&mut stream) {
            Ok((WorkerToParent::RevokeAck { .. }, _)) => {
                revoke_ack_received = true;
            }
            Ok((WorkerToParent::OwnedFrame { .. }, _)) => {
                if revoke_ack_received {
                    frames_after_revoke += 1;
                }
            }
            Ok((WorkerToParent::InputRejectedAfterRevoke { .. }, _)) => {
                inputs_rejected_after_revoke += 1;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    drop(stream);

    // Wait for clean exit (bounded 10s)
    let exit_deadline = Instant::now() + Duration::from_secs(10);
    let mut clean_exit = false;
    let mut exit_code: Option<i32> = None;
    let mut forced_stop_used = false;
    while Instant::now() < exit_deadline {
        if let Some(status) = child.try_wait()? {
            clean_exit = status.success();
            exit_code = status.code();
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }
    if exit_code.is_none() {
        forced_stop_used = true;
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &scope_unit])
            .status();
        let _ = child.kill();
        let status = child.wait()?;
        exit_code = status.code();
    }
    let revocation_to_exit_ms = revoke_started.elapsed().as_millis() as u64;

    // Wait briefly and verify ZERO surviving PIDs in the worker scope!
    thread::sleep(Duration::from_millis(250));
    let surviving_scope_pids = find_pids_in_cgroup(&scope_unit);

    // Verify dummy human profile remained completely untouched
    let secret_after = fs::read(&secret_file)?;
    let secret_mtime_after = fs::metadata(&secret_file)?.modified()?;
    let human_profile_untouched =
        secret_after == secret_payload && secret_mtime_after == secret_mtime_before;

    let (clicks_observed, focus_events_observed, blur_events_observed, page_ext_visible) =
        match state_after_input {
            WorkerToParent::StateSnapshot {
                click_count,
                focus_count,
                blur_count,
                extensions_visible,
                ..
            } => (click_count, focus_count, blur_count, extensions_visible),
            _ => (0, 0, 0, true),
        };

    let focus_and_input_ok =
        clicks_observed >= 1 && focus_events_observed >= 1 && blur_events_observed >= 1;
    let owned_frames_ok =
        frames_before_revoke >= 5 && last_owned_frame_bytes_ok && owned_frame_checksums.len() >= 2;
    let isolation_ok = all_in_single_cgroup
        && all_renderers_sandboxed
        && dbus_stripped_at_launch
        && dbus_non_disabled_hits == 0
        && human_profile_proc_refs == 0
        && root_cache_isolated
        && !worker_extensions_visible
        && !page_ext_visible
        && file_nav_blocked
        && human_profile_untouched;
    let revocation_ok = revoke_ack_received
        && frames_after_revoke == 0
        && clean_exit
        && !forced_stop_used
        && surviving_scope_pids.is_empty();

    let all_ok = owned_frames_ok && focus_and_input_ok && isolation_ok && revocation_ok;

    Ok(json!({
        "probe": "confined-worker",
        "issues": ["BWB-1454", "BWB-1455"],
        "runtime_version": runtime_version,
        "ok": all_ok,
        "confinement": {
            "scope_unit": scope_unit,
            "worker_pid": worker_pid,
            "worker_reported_cgroup": worker_reported_cgroup,
            "distinct_cgroups": tree.distinct_cgroups,
            "all_in_single_cgroup": all_in_single_cgroup,
            "process_count": tree.readable_processes,
            "renderer_count": renderers.len(),
            "all_renderers_sandboxed": all_renderers_sandboxed,
            "renderer_sandbox_details": renderers.iter().map(|r| json!({
                "pid": r.pid,
                "no_new_privs": r.sandbox.no_new_privs,
                "seccomp_mode": r.sandbox.seccomp_mode,
                "seccomp_filters": r.sandbox.seccomp_filters,
                "cap_eff_zero": r.sandbox.cap_eff_zero,
                "isolated_pid_ns": r.sandbox.isolated_pid_ns,
                "isolated_user_ns": r.sandbox.isolated_user_ns,
                "isolated_net_ns": r.sandbox.isolated_net_ns,
            })).collect::<Vec<_>>(),
            "dbus_env_before_cef_init": worker_dbus_before_cef,
            "dbus_env_after_cef_init": worker_dbus_after_cef,
            "dbus_env_values_in_tree": dbus_env_vals_in_tree,
            "dbus_stripped_at_launch": dbus_stripped_at_launch,
            "extensions_disabled_verified": !worker_extensions_visible && !page_ext_visible,
            "root_cache_isolated": root_cache_isolated,
            "human_profile_proc_refs": human_profile_proc_refs,
            "file_url_to_human_profile_blocked": file_nav_blocked,
            "human_profile_untouched": human_profile_untouched,
            "pss_mib": (tree.pss_mib() * 100.0).round() / 100.0,
            "cgroup_current_mib": cgroup
                .as_ref()
                .and_then(|c| c.memory_current_bytes)
                .map(|b| ((b as f64 / (1024.0 * 1024.0)) * 100.0).round() / 100.0),
            "ok": isolation_ok,
        },
        "owned_frame_stream": {
            "frames_received_before_revoke": frames_before_revoke,
            "distinct_frame_checksums": owned_frame_checksums.len(),
            "frame_dimensions": first_frame_dims,
            "bytes_and_checksum_verified": last_owned_frame_bytes_ok,
            "ok": owned_frames_ok,
        },
        "desktop_focus_and_input": {
            "clicks_applied": clicks_observed,
            "focus_events": focus_events_observed,
            "blur_events": blur_events_observed,
            "ok": focus_and_input_ok,
        },
        "revocation_and_shutdown": {
            "revoke_ack_received": revoke_ack_received,
            "frames_after_revoke": frames_after_revoke,
            "inputs_rejected_after_revoke": inputs_rejected_after_revoke,
            "revocation_to_exit_ms": revocation_to_exit_ms,
            "clean_exit": clean_exit,
            "exit_code": exit_code,
            "forced_stop_used": forced_stop_used,
            "surviving_scope_pids": surviving_scope_pids,
            "ok": revocation_ok,
        }
    }))
}

// --- Confined worker child implementation ---

struct WorkerChildShared {
    stream: Mutex<UnixStream>,
    cdp: Arc<Mutex<CdpBroker>>,
    browser_id: AtomicI32,
    revoked: AtomicBool,
    frames_sent: AtomicU64,
    last_frame_sent_at: Mutex<Instant>,
    loaded_tx: Mutex<Option<mpsc::Sender<()>>>,
}

impl WorkerChildShared {
    fn send_msg(&self, msg: &WorkerToParent, extra: &[u8]) {
        if let Ok(mut sock) = self.stream.lock() {
            let _ = write_sock_msg(&mut sock, msg, extra);
        }
    }
}

wrap_client! {
    struct WorkerChildClient {
        shared: Arc<WorkerChildShared>,
    }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(WorkerChildRender::new(Arc::clone(&self.shared)))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(WorkerChildLoad::new(Arc::clone(&self.shared)))
        }
        fn request_handler(&self) -> Option<RequestHandler> {
            Some(WorkerChildRequest::new(Arc::clone(&self.shared)))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(WorkerChildLife::new(Arc::clone(&self.shared)))
        }
    }
}

wrap_render_handler! {
    struct WorkerChildRender {
        shared: Arc<WorkerChildShared>,
    }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = Rect {
                    width: WORKER_VIEW_WIDTH,
                    height: WORKER_VIEW_HEIGHT,
                    ..Default::default()
                };
            }
        }
        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> i32 {
            let Some(info) = info else { return 0 };
            let screen = Rect {
                width: WORKER_VIEW_WIDTH,
                height: WORKER_VIEW_HEIGHT,
                ..Default::default()
            };
            info.device_scale_factor = 1.0;
            info.depth = 24;
            info.depth_per_component = 8;
            info.is_monochrome = 0;
            info.rect = screen.clone();
            info.available_rect = screen;
            1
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
            if kind != PaintElementType::VIEW
                || buffer.is_null()
                || width <= 0
                || height <= 0
                || self.shared.revoked.load(Ordering::Acquire)
            {
                return;
            }
            {
                let mut last = self.shared.last_frame_sent_at.lock().unwrap();
                if last.elapsed() < Duration::from_millis(60) {
                    return;
                }
                *last = Instant::now();
            }
            let len = (width as usize) * (height as usize) * 4;
            // SAFETY: CEF owns the BGRA surface until on_paint returns.
            let bytes = unsafe { std::slice::from_raw_parts(buffer, len) };
            let seq = self.shared.frames_sent.fetch_add(1, Ordering::Relaxed) + 1;
            let checksum = fnv1a_64(bytes);
            let mid = ((height as usize / 2) * (width as usize) + (width as usize / 2)) * 4;
            let center_bgra = if mid + 4 <= bytes.len() {
                [bytes[mid], bytes[mid + 1], bytes[mid + 2], bytes[mid + 3]]
            } else {
                [0; 4]
            };
            if self.shared.revoked.load(Ordering::Acquire) {
                return;
            }
            self.shared.send_msg(
                &WorkerToParent::OwnedFrame {
                    seq,
                    width: width as u32,
                    height: height as u32,
                    byte_len: bytes.len(),
                    checksum,
                    center_bgra,
                },
                bytes,
            );
        }
    }
}

wrap_load_handler! {
    struct WorkerChildLoad {
        shared: Arc<WorkerChildShared>,
    }
    impl LoadHandler {
        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _status: i32,
        ) {
            if frame.is_some_and(|f| f.is_main() != 0)
                && let Some(tx) = self.shared.loaded_tx.lock().unwrap().take()
            {
                let _ = tx.send(());
            }
        }
    }
}

wrap_request_handler! {
    struct WorkerChildRequest {
        shared: Arc<WorkerChildShared>,
    }
    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _gesture: i32,
            _redirect: i32,
        ) -> i32 {
            let Some(req) = request else { return 1 };
            let url = CefString::from(&req.url()).to_string();
            if url.starts_with("file://") {
                self.shared.send_msg(&WorkerToParent::FileBlocked { url, blocked: true }, &[]);
                return 1;
            }
            0
        }
    }
}

wrap_life_span_handler! {
    struct WorkerChildLife {
        shared: Arc<WorkerChildShared>,
    }
    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            self.shared.browser_id.store(bid, Ordering::Relaxed);
            let mut regs = Vec::new();
            if let Some(host) = browser.host() {
                host.notify_screen_info_changed();
                let mut obs = CompatCdpObserver::new(Arc::clone(&self.shared.cdp));
                if let Some(reg) = host.add_dev_tools_message_observer(Some(&mut obs)) {
                    regs.push(reg);
                }
            }
            COMPAT_UI_REG.with(|reg| {
                let mut r = reg.borrow_mut();
                r.browsers.insert(bid, browser.clone());
                r.registrations.insert(bid, regs);
            });
        }
        fn on_before_close(&self, browser: Option<&mut Browser>) {
            let bid = browser
                .map(|b| b.identifier())
                .unwrap_or_else(|| self.shared.browser_id.load(Ordering::Relaxed));
            COMPAT_UI_REG.with(|reg| {
                let mut r = reg.borrow_mut();
                r.registrations.remove(&bid);
                r.browsers.remove(&bid);
                if r.browsers.is_empty() {
                    quit_message_loop();
                }
            });
        }
    }
}

enum WorkerUiCmd {
    StartBrowser {
        shared: Arc<WorkerChildShared>,
        url: String,
    },
    SetFocus {
        shared: Arc<WorkerChildShared>,
        focused: bool,
    },
    ClickAt {
        shared: Arc<WorkerChildShared>,
        x: f32,
        y: f32,
    },
    AttemptNav {
        shared: Arc<WorkerChildShared>,
        url: String,
    },
    RevokeAndClose {
        shared: Arc<WorkerChildShared>,
    },
}

wrap_task! {
    struct RunWorkerUiCmd {
        cmd: Arc<Mutex<Option<WorkerUiCmd>>>,
    }
    impl Task {
        fn execute(&self) {
            let Some(cmd) = self.cmd.lock().unwrap().take() else { return };
            match cmd {
                WorkerUiCmd::StartBrowser { shared, url } => {
                    let mut client = WorkerChildClient::new(Arc::clone(&shared));
                    let winfo = WindowInfo::default().set_as_windowless(0);
                    let bsettings = BrowserSettings {
                        windowless_frame_rate: 30,
                        ..Default::default()
                    };
                    let _ = browser_host_create_browser_sync(
                        Some(&winfo),
                        Some(&mut client),
                        Some(&url.as_str().into()),
                        Some(&bsettings),
                        None,
                        None,
                    );
                }
                WorkerUiCmd::SetFocus { shared, focused } => {
                    if shared.revoked.load(Ordering::Acquire) {
                        shared.send_msg(
                            &WorkerToParent::InputRejectedAfterRevoke {
                                kind: "set_focus".into(),
                            },
                            &[],
                        );
                        return;
                    }
                    let bid = shared.browser_id.load(Ordering::Relaxed);
                    let browser = COMPAT_UI_REG.with(|r| r.borrow().browsers.get(&bid).cloned());
                    if let Some(host) = browser.and_then(|b| b.host()) {
                        host.set_focus(i32::from(focused));
                    }
                }
                WorkerUiCmd::ClickAt { shared, x, y } => {
                    if shared.revoked.load(Ordering::Acquire) {
                        shared.send_msg(
                            &WorkerToParent::InputRejectedAfterRevoke {
                                kind: "click_at".into(),
                            },
                            &[],
                        );
                        return;
                    }
                    let bid = shared.browser_id.load(Ordering::Relaxed);
                    let browser = COMPAT_UI_REG.with(|r| r.borrow().browsers.get(&bid).cloned());
                    if let Some(host) = browser.and_then(|b| b.host()) {
                        host.set_focus(1);
                        pointer::dispatch_pointer(&host, x, y, 0, &PointerAction::Move);
                        pointer::dispatch_pointer(
                            &host,
                            x,
                            y,
                            FLAG_LEFT_BUTTON,
                            &PointerAction::Button {
                                button: PointerButton::Left,
                                down: true,
                                count: 1,
                            },
                        );
                        pointer::dispatch_pointer(
                            &host,
                            x,
                            y,
                            0,
                            &PointerAction::Button {
                                button: PointerButton::Left,
                                down: false,
                                count: 1,
                            },
                        );
                    }
                }
                WorkerUiCmd::AttemptNav { shared, url } => {
                    let bid = shared.browser_id.load(Ordering::Relaxed);
                    let browser = COMPAT_UI_REG.with(|r| r.borrow().browsers.get(&bid).cloned());
                    if let Some(frame) = browser.and_then(|b| b.main_frame()) {
                        frame.load_url(Some(&url.as_str().into()));
                    }
                }
                WorkerUiCmd::RevokeAndClose { shared } => {
                    shared.revoked.store(true, Ordering::Release);
                    let sent = shared.frames_sent.load(Ordering::Relaxed);
                    shared.send_msg(
                        &WorkerToParent::RevokeAck {
                            frames_sent_before_revoke: sent,
                        },
                        &[],
                    );
                    let hosts: Vec<BrowserHost> = COMPAT_UI_REG.with(|reg| {
                        let mut r = reg.borrow_mut();
                        r.shutting_down = true;
                        r.registrations.clear();
                        r.browsers.values().filter_map(|b| b.host()).collect()
                    });
                    if hosts.is_empty() {
                        quit_message_loop();
                    } else {
                        for host in hosts {
                            host.close_browser(1);
                        }
                    }
                }
            }
        }
    }
}

fn post_worker_ui(cmd: WorkerUiCmd) {
    let mut task = RunWorkerUiCmd::new(Arc::new(Mutex::new(Some(cmd))));
    let _ = post_task(ThreadId::UI, Some(&mut task));
}

fn run_confined_worker_child(cli: &CompatCli, main_args: Option<&MainArgs>) -> Result<Value> {
    let sock_path = cli
        .worker_socket
        .as_ref()
        .context("confined-worker-child requires --worker-socket=<path>")?;
    let worker_url = cli
        .worker_url
        .as_ref()
        .context("confined-worker-child requires --worker-url=<url>")?
        .clone();

    let dbus_before_cef = env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let home = PathBuf::from(env::var("HOME").context("missing HOME in worker")?);
    let cache_dir = home.join("cef-cache");
    let switches = CompatSwitches {
        disable_extensions: true,
        ozone_platform: cli.ozone_platform.clone(),
        disable_gpu: cli.disable_gpu,
        extra_switches: Vec::new(),
    };
    let guard = CompatCefGuard::initialize(main_args, switches, Some(&cache_dir))?;
    let dbus_after_cef = env::var("DBUS_SESSION_BUS_ADDRESS").ok();

    let stream = UnixStream::connect(sock_path)
        .with_context(|| format!("connect to parent socket {}", sock_path.display()))?;
    let mut reader_stream = stream.try_clone()?;
    reader_stream.set_read_timeout(Some(Duration::from_secs(15)))?;

    let (loaded_tx, loaded_rx) = mpsc::channel::<()>();
    let cdp = Arc::new(Mutex::new(CdpBroker::default()));
    let shared = Arc::new(WorkerChildShared {
        stream: Mutex::new(stream),
        cdp: Arc::clone(&cdp),
        browser_id: AtomicI32::new(0),
        revoked: AtomicBool::new(false),
        frames_sent: AtomicU64::new(0),
        last_frame_sent_at: Mutex::new(Instant::now() - Duration::from_secs(1)),
        loaded_tx: Mutex::new(Some(loaded_tx)),
    });

    let root_cache = guard.root_dir.to_string_lossy().into_owned();
    let shared_ctrl = Arc::clone(&shared);
    let url_for_start = worker_url.clone();

    let ctrl_thread = thread::Builder::new()
        .name("compat-worker-ctrl".into())
        .spawn(move || {
            post_worker_ui(WorkerUiCmd::StartBrowser {
                shared: Arc::clone(&shared_ctrl),
                url: url_for_start,
            });
            let _ = loaded_rx.recv_timeout(Duration::from_secs(15));

            let bid = shared_ctrl.browser_id.load(Ordering::Relaxed);
            let ext_visible = cdp_eval_json(
                bid,
                &shared_ctrl.cdp,
                "Boolean(window.__extensionsVisible)",
                Duration::from_secs(3),
            )
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

            shared_ctrl.send_msg(
                &WorkerToParent::Ready {
                    worker_pid: std::process::id(),
                    root_cache_path: root_cache,
                    cgroup_path: read_proc_cgroup(std::process::id()),
                    dbus_env_before_cef_init: dbus_before_cef,
                    dbus_env_after_cef_init: dbus_after_cef,
                    extensions_visible: ext_visible,
                },
                &[],
            );

            loop {
                match read_sock_msg::<ParentToWorker>(&mut reader_stream) {
                    Ok((ParentToWorker::SetFocus { focused }, _)) => {
                        post_worker_ui(WorkerUiCmd::SetFocus {
                            shared: Arc::clone(&shared_ctrl),
                            focused,
                        });
                    }
                    Ok((ParentToWorker::ClickAt { x, y }, _)) => {
                        post_worker_ui(WorkerUiCmd::ClickAt {
                            shared: Arc::clone(&shared_ctrl),
                            x,
                            y,
                        });
                    }
                    Ok((ParentToWorker::QueryState { tag }, _)) => {
                        let bid = shared_ctrl.browser_id.load(Ordering::Relaxed);
                        let val = cdp_eval_json(
                            bid,
                            &shared_ctrl.cdp,
                            "({ clicks: window.__clickCount, focus: window.__focusCount, blur: window.__blurCount, tick: window.__frameTick, ext: window.__extensionsVisible, url: location.href })",
                            Duration::from_secs(3),
                        )
                        .unwrap_or(Value::Null);
                        shared_ctrl.send_msg(
                            &WorkerToParent::StateSnapshot {
                                tag,
                                click_count: val.get("clicks").and_then(|v| v.as_i64()).unwrap_or(0),
                                focus_count: val.get("focus").and_then(|v| v.as_i64()).unwrap_or(0),
                                blur_count: val.get("blur").and_then(|v| v.as_i64()).unwrap_or(0),
                                frame_tick: val.get("tick").and_then(|v| v.as_i64()).unwrap_or(0),
                                extensions_visible: val
                                    .get("ext")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false),
                                url: val
                                    .get("url")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned(),
                            },
                            &[],
                        );
                    }
                    Ok((ParentToWorker::AttemptBlockedFileNav { url }, _)) => {
                        post_worker_ui(WorkerUiCmd::AttemptNav {
                            shared: Arc::clone(&shared_ctrl),
                            url,
                        });
                    }
                    Ok((ParentToWorker::Revoke, _)) => {
                        shared_ctrl.revoked.store(true, Ordering::Release);
                        post_worker_ui(WorkerUiCmd::RevokeAndClose {
                            shared: Arc::clone(&shared_ctrl),
                        });
                        // Continue reading briefly to reject any trailing post-revoke inputs
                        let _ = reader_stream.set_read_timeout(Some(Duration::from_millis(120)));
                        while let Ok((trailing, _)) = read_sock_msg::<ParentToWorker>(&mut reader_stream) {
                            let kind = match trailing {
                                ParentToWorker::ClickAt { .. } => "click_at",
                                ParentToWorker::SetFocus { .. } => "set_focus",
                                ParentToWorker::QueryState { .. } => "query_state",
                                ParentToWorker::AttemptBlockedFileNav { .. } => "attempt_nav",
                                ParentToWorker::Revoke => "revoke",
                            };
                            shared_ctrl.send_msg(
                                &WorkerToParent::InputRejectedAfterRevoke {
                                    kind: kind.into(),
                                },
                                &[],
                            );
                        }
                        break;
                    }
                    Err(_) => {
                        post_worker_ui(WorkerUiCmd::RevokeAndClose {
                            shared: Arc::clone(&shared_ctrl),
                        });
                        break;
                    }
                }
            }
        })
        .context("spawn confined-worker-child control thread")?;

    run_message_loop();
    let _ = ctrl_thread.join();
    guard.shutdown();

    Ok(json!({ "ok": true }))
}

// ============================================================================
// CASE 3: `sites-media-16k` (BWB-1457..BWB-1461)
// ============================================================================

fn count_open_fds(pid: u32) -> usize {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|rd| rd.count())
        .unwrap_or(0)
}

fn count_zombies_and_strays(parent_pid: u32) -> (usize, Vec<u32>) {
    let mut zombies = 0usize;
    let mut strays = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return (0, strays);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == parent_pid {
            continue;
        }
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let rest: Vec<&str> = stat[rparen + 1..].split_ascii_whitespace().collect();
        if rest.len() < 2 {
            continue;
        }
        let state = rest[0];
        let ppid = rest[1].parse::<u32>().unwrap_or(0);
        if ppid == parent_pid && state == "Z" {
            zombies += 1;
        }
        if ppid == parent_pid
            && let Ok(cmd) = fs::read(format!("/proc/{pid}/cmdline"))
            && String::from_utf8_lossy(&cmd).contains("omasium-cef")
        {
            strays.push(pid);
        }
    }
    (zombies, strays)
}

fn audit_xdg_portals_read_only() -> Value {
    let bus_available = env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some();
    let interfaces = [
        "FileChooser",
        "ScreenCast",
        "Camera",
        "Notification",
        "Print",
    ];
    let mut portal_map = serde_json::Map::new();

    for iface in interfaces {
        let fq = format!("org.freedesktop.portal.{iface}");
        let output = Command::new("busctl")
            .args([
                "--user",
                "introspect",
                "org.freedesktop.portal.Desktop",
                "/org/freedesktop/portal/desktop",
                &fq,
            ])
            .output();
        match output {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                let mut version: Option<u64> = None;
                let mut props = BTreeMap::new();
                let mut methods = Vec::new();
                for line in text.lines().skip(1) {
                    let cols: Vec<&str> = line.split_ascii_whitespace().collect();
                    if cols.len() < 4 {
                        continue;
                    }
                    let member = cols[0].trim_start_matches('.');
                    let kind = cols[1];
                    let val = cols[3];
                    if kind == "method" {
                        methods.push(member.to_owned());
                    } else if kind == "property" {
                        if member == "version" {
                            version = val.parse::<u64>().ok();
                        } else {
                            props.insert(member.to_owned(), val.to_owned());
                        }
                    }
                }
                portal_map.insert(
                    iface.to_owned(),
                    json!({
                        "interface": fq,
                        "available": true,
                        "version": version,
                        "methods": methods,
                        "properties": props,
                    }),
                );
            }
            Ok(out) => {
                portal_map.insert(
                    iface.to_owned(),
                    json!({
                        "interface": fq,
                        "available": false,
                        "error": String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                    }),
                );
            }
            Err(e) => {
                portal_map.insert(
                    iface.to_owned(),
                    json!({
                        "interface": fq,
                        "available": false,
                        "error": e.to_string(),
                    }),
                );
            }
        }
    }

    let units = [
        "xdg-desktop-portal",
        "xdg-desktop-portal-hyprland",
        "xdg-desktop-portal-gtk",
        "pipewire",
        "pipewire-pulse",
        "wireplumber",
    ];
    let mut services = serde_json::Map::new();
    for unit in units {
        let state = Command::new("systemctl")
            .args(["--user", "is-active", unit])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        services.insert(unit.to_owned(), Value::String(state));
    }

    let required_ready = ["FileChooser", "ScreenCast", "Camera", "Notification"]
        .iter()
        .all(|k| {
            portal_map
                .get(*k)
                .and_then(|v| v.get("available"))
                .and_then(|v| v.as_bool())
                == Some(true)
        });

    json!({
        "read_only_audit": true,
        "interactive_os_dialogs_triggered": false,
        "dbus_session_bus_present": bus_available,
        "interfaces": portal_map,
        "user_services": services,
        "required_portals_available": required_ready,
    })
}

fn run_sites_media_16k_coordinator(cli: &CompatCli, runtime_version: &str) -> Result<Value> {
    let exe = env::current_exe().context("cannot determine omasium-cef path")?;
    let page_size_bytes = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };

    // 1. Read-only XDG Desktop Portal & PipeWire audit (needs host DBUS_SESSION_BUS_ADDRESS)
    let portals = audit_xdg_portals_read_only();

    // 2. Run real CEF 158 media/WebGL2/Wasm/codec/MSE/EME/PDF child session
    let mut media_cmd = Command::new(&exe);
    media_cmd.args([
        "--probe-compat",
        "sites-media-child",
        "--json",
        "--fixtures-dir",
        &cli.fixtures_dir.to_string_lossy(),
    ]);
    if let Some(ref ozone) = cli.ozone_platform {
        if ozone == "wayland" {
            omasium::apply_wayland_cef_gpu_env(&mut media_cmd);
        }
        media_cmd.arg(format!("--ozone-platform={ozone}"));
    }
    if cli.disable_gpu {
        media_cmd.arg("--disable-gpu");
    }
    let media_out = media_cmd
        .output()
        .context("failed to run sites-media-child")?;
    let media_stdout = String::from_utf8_lossy(&media_out.stdout);
    let media_stderr = String::from_utf8_lossy(&media_out.stderr);
    let media_json: Value = parse_json_tolerant(media_stdout.trim()).with_context(|| {
        format!(
            "sites-media-child failed (exit={:?}); stderr_tail={}",
            media_out.status.code(),
            stderr_tail(&media_stderr, 12)
        )
    })?;

    // 3. Worker churn stability: 5 rapid start/stop confined worker cycles
    let server = CompatHttpServer::start(&cli.fixtures_dir)?;
    let churn_url = server.url("/worker-frame.html");
    let has_systemd = systemd_run_available();
    let self_pid = std::process::id();
    let open_fds_before = count_open_fds(self_pid);
    let mut churn_cycles = Vec::new();
    let mut total_zombies = 0usize;
    let mut total_strays = 0usize;

    for cycle in 1..=5u32 {
        let cycle_start = Instant::now();
        let home = tempfile::Builder::new()
            .prefix(&format!("om-churn-{cycle}-"))
            .tempdir_in("/tmp")?;
        let scope_unit = format!("omasium-compat-churn-{self_pid}-{cycle}.scope");
        let mut cmd = if has_systemd {
            let mut c = Command::new("systemd-run");
            c.args([
                "--user",
                "--scope",
                "--quiet",
                &format!("--unit={scope_unit}"),
                "-p",
                "MemoryAccounting=yes",
                "--",
                "env",
                "-u",
                "DBUS_SESSION_BUS_ADDRESS",
            ]);
            c.arg(&exe);
            c
        } else {
            let mut c = Command::new(&exe);
            c.env_remove("DBUS_SESSION_BUS_ADDRESS");
            c
        };
        cmd.args([
            "--probe-compat",
            "churn-worker",
            "--json",
            "--disable-extensions",
            "--ozone-platform=headless",
            "--disable-gpu",
            &format!("--worker-url={churn_url}"),
        ]);
        cmd.env("HOME", home.path())
            .env("TMPDIR", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_CACHE_HOME", home.path().join("cache"))
            .env("XDG_DATA_HOME", home.path().join("data"))
            .env("XDG_STATE_HOME", home.path().join("state"))
            .env("LANGUAGE", "en_US")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET");

        let out = cmd
            .output()
            .with_context(|| format!("churn cycle {cycle} spawn failed"))?;
        let wall_ms = cycle_start.elapsed().as_millis() as u64;
        let parsed = parse_json_tolerant(String::from_utf8_lossy(&out.stdout).trim()).ok();
        let (zombies, strays) = count_zombies_and_strays(self_pid);
        let fds_now = count_open_fds(self_pid);
        total_zombies += zombies;
        total_strays += strays.len();

        let single_cg = parsed
            .as_ref()
            .and_then(|v| v.get("all_in_single_cgroup"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let sandboxed = parsed
            .as_ref()
            .and_then(|v| v.get("all_renderers_sandboxed"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        churn_cycles.push(json!({
            "cycle": cycle,
            "exit_code": out.status.code(),
            "ok": out.status.success() && parsed.as_ref().and_then(|v| v.get("ok")).and_then(|v| v.as_bool()) == Some(true),
            "wall_ms": wall_ms,
            "scope_unit": has_systemd.then_some(scope_unit),
            "all_in_single_cgroup": single_cg,
            "all_renderers_sandboxed": sandboxed,
            "parent_open_fds_after": fds_now,
            "zombies_after": zombies,
            "stray_children_after": strays,
        }));
    }
    let open_fds_after = count_open_fds(self_pid);
    let fd_delta = open_fds_after as i64 - open_fds_before as i64;
    let cycles_passed = churn_cycles
        .iter()
        .filter(|c| c.get("ok").and_then(|v| v.as_bool()) == Some(true))
        .count();
    let churn_ok = cycles_passed == 5 && total_zombies == 0 && total_strays == 0 && fd_delta <= 0;

    let media_ok = media_json.get("ok").and_then(|v| v.as_bool()) == Some(true);
    let portals_ok = portals
        .get("required_portals_available")
        .and_then(|v| v.as_bool())
        == Some(true);

    let all_ok = media_ok && portals_ok && churn_ok;

    Ok(json!({
        "probe": "sites-media-16k",
        "issues": ["BWB-1457", "BWB-1458", "BWB-1459", "BWB-1460", "BWB-1461"],
        "runtime_version": runtime_version,
        "page_size_bytes": page_size_bytes,
        "ok": all_ok,
        "media_webgl_wasm_pdf": media_json,
        "xdg_portals_audit": portals,
        "worker_churn_5x": {
            "cycles_requested": 5,
            "cycles_passed": cycles_passed,
            "open_fds_before": open_fds_before,
            "open_fds_after": open_fds_after,
            "fd_delta": fd_delta,
            "total_zombies_observed": total_zombies,
            "total_stray_children_observed": total_strays,
            "cycles": churn_cycles,
            "ok": churn_ok,
        }
    }))
}

fn parse_json_tolerant(raw: &str) -> Result<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        return Ok(v);
    }
    if let (Some(first), Some(last)) = (raw.find('{'), raw.rfind('}'))
        && last > first
    {
        return Ok(serde_json::from_str::<Value>(&raw[first..=last])?);
    }
    bail!("no JSON object found in output")
}

fn stderr_tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join(" | ")
}

// --- `sites-media-child`: Real CEF 158 WebGL2 + Wasm 16 KiB + Codecs/MSE/EME + PDF check ---

#[derive(Clone, Debug, Default, Serialize)]
struct PdfPixelStats {
    paints: u64,
    width: u32,
    height: u32,
    non_white_non_black_sampled: u64,
    sentinel_blue_hits: u64,
    sentinel_green_hits: u64,
    distinct_sampled_colors: usize,
}

struct MediaTabShared {
    width: i32,
    height: i32,
    browser_id: AtomicI32,
    cdp: Arc<Mutex<CdpBroker>>,
    loaded_tx: Mutex<Option<mpsc::Sender<String>>>,
    software_paints: AtomicU64,
    pdf_stats: Mutex<PdfPixelStats>,
    download_triggered: AtomicBool,
    download_suggested_name: Mutex<Option<String>>,
    download_mime_type: Mutex<Option<String>>,
}

wrap_client! {
    struct MediaTabClient {
        shared: Arc<MediaTabShared>,
    }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(MediaTabRender::new(Arc::clone(&self.shared)))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(MediaTabLoad::new(Arc::clone(&self.shared)))
        }
        fn download_handler(&self) -> Option<DownloadHandler> {
            Some(MediaTabDownload::new(Arc::clone(&self.shared)))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(MediaTabLife::new(Arc::clone(&self.shared)))
        }
    }
}

wrap_render_handler! {
    struct MediaTabRender {
        shared: Arc<MediaTabShared>,
    }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = Rect {
                    width: self.shared.width,
                    height: self.shared.height,
                    ..Default::default()
                };
            }
        }
        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> i32 {
            let Some(info) = info else { return 0 };
            let screen = Rect {
                width: self.shared.width,
                height: self.shared.height,
                ..Default::default()
            };
            info.device_scale_factor = 1.0;
            info.depth = 24;
            info.depth_per_component = 8;
            info.is_monochrome = 0;
            info.rect = screen.clone();
            info.available_rect = screen;
            1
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
            let paints = self.shared.software_paints.fetch_add(1, Ordering::Relaxed) + 1;
            let len = (width as usize) * (height as usize) * 4;
            // SAFETY: CEF owns the BGRA buffer until on_paint returns.
            let bytes = unsafe { std::slice::from_raw_parts(buffer, len) };
            let mut non_wb = 0u64;
            let mut blue_hits = 0u64;
            let mut green_hits = 0u64;
            let mut colors = std::collections::HashSet::new();
            for px in bytes.as_chunks::<4>().0.iter().step_by(32) {
                let (b, g, r) = (px[0], px[1], px[2]);
                if colors.len() < 256 {
                    colors.insert((r >> 3, g >> 3, b >> 3));
                }
                let is_black = r < 8 && g < 8 && b < 8;
                let is_white = r > 247 && g > 247 && b > 247;
                if !is_black && !is_white {
                    non_wb += 1;
                }
                // Sentinel blue banner in sample.pdf: RGB ~(30, 136, 229)
                if r.abs_diff(30) <= 20 && g.abs_diff(136) <= 20 && b.abs_diff(229) <= 20 {
                    blue_hits += 1;
                }
                // Sentinel green block in sample.pdf: RGB ~(46, 204, 113)
                if r.abs_diff(46) <= 20 && g.abs_diff(204) <= 20 && b.abs_diff(113) <= 20 {
                    green_hits += 1;
                }
            }
            *self.shared.pdf_stats.lock().unwrap() = PdfPixelStats {
                paints,
                width: width as u32,
                height: height as u32,
                non_white_non_black_sampled: non_wb,
                sentinel_blue_hits: blue_hits,
                sentinel_green_hits: green_hits,
                distinct_sampled_colors: colors.len(),
            };
        }
    }
}

wrap_load_handler! {
    struct MediaTabLoad {
        shared: Arc<MediaTabShared>,
    }
    impl LoadHandler {
        fn on_load_end(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _status: i32,
        ) {
            if let Some(frame) = frame.filter(|f| f.is_main() != 0)
                && let Some(tx) = self.shared.loaded_tx.lock().unwrap().take()
            {
                let _ = tx.send(CefString::from(&frame.url()).to_string());
            }
        }
    }
}

wrap_download_handler! {
    struct MediaTabDownload {
        shared: Arc<MediaTabShared>,
    }
    impl DownloadHandler {
        fn on_before_download(
            &self,
            _browser: Option<&mut Browser>,
            download_item: Option<&mut DownloadItem>,
            suggested_name: Option<&CefString>,
            _callback: Option<&mut BeforeDownloadCallback>,
        ) -> i32 {
            self.shared.download_triggered.store(true, Ordering::Relaxed);
            if let Some(name) = suggested_name {
                *self.shared.download_suggested_name.lock().unwrap() = Some(name.to_string());
            }
            if let Some(item) = download_item {
                let mime = CefString::from(&item.mime_type()).to_string();
                *self.shared.download_mime_type.lock().unwrap() = Some(mime);
            }
            // Do not call callback.cont() -> cancels file write cleanly without disk clutter.
            1
        }
    }
}

wrap_life_span_handler! {
    struct MediaTabLife {
        shared: Arc<MediaTabShared>,
    }
    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut Browser>) {
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            self.shared.browser_id.store(bid, Ordering::Relaxed);
            let mut regs = Vec::new();
            if let Some(host) = browser.host() {
                host.notify_screen_info_changed();
                let mut obs = CompatCdpObserver::new(Arc::clone(&self.shared.cdp));
                if let Some(reg) = host.add_dev_tools_message_observer(Some(&mut obs)) {
                    regs.push(reg);
                }
            }
            COMPAT_UI_REG.with(|reg| {
                let mut r = reg.borrow_mut();
                r.browsers.insert(bid, browser.clone());
                r.registrations.insert(bid, regs);
            });
        }
        fn on_before_close(&self, browser: Option<&mut Browser>) {
            let bid = browser
                .map(|b| b.identifier())
                .unwrap_or_else(|| self.shared.browser_id.load(Ordering::Relaxed));
            COMPAT_UI_REG.with(|reg| {
                let mut r = reg.borrow_mut();
                r.registrations.remove(&bid);
                r.browsers.remove(&bid);
                if r.shutting_down && r.browsers.is_empty() {
                    quit_message_loop();
                }
            });
        }
    }
}

enum MediaUiCmd {
    CreateTab {
        shared: Arc<MediaTabShared>,
        url: String,
        reply: mpsc::Sender<Result<i32>>,
    },
    ShutdownAll,
}

wrap_task! {
    struct RunMediaUiCmd {
        cmd: Arc<Mutex<Option<MediaUiCmd>>>,
    }
    impl Task {
        fn execute(&self) {
            let Some(cmd) = self.cmd.lock().unwrap().take() else { return };
            match cmd {
                MediaUiCmd::CreateTab { shared, url, reply } => {
                    let res = (|| -> Result<i32> {
                        let mut client = MediaTabClient::new(Arc::clone(&shared));
                        let winfo = WindowInfo::default().set_as_windowless(0);
                        let bsettings = BrowserSettings {
                            windowless_frame_rate: 30,
                            ..Default::default()
                        };
                        let browser = browser_host_create_browser_sync(
                            Some(&winfo),
                            Some(&mut client),
                            Some(&url.as_str().into()),
                            Some(&bsettings),
                            None,
                            None,
                        )
                        .context("create_browser_sync returned None in sites-media-child")?;
                        Ok(browser.identifier())
                    })();
                    let _ = reply.send(res);
                }
                MediaUiCmd::ShutdownAll => {
                    let hosts: Vec<BrowserHost> = COMPAT_UI_REG.with(|reg| {
                        let mut r = reg.borrow_mut();
                        r.shutting_down = true;
                        r.registrations.clear();
                        r.browsers.values().filter_map(|b| b.host()).collect()
                    });
                    if hosts.is_empty() {
                        quit_message_loop();
                    } else {
                        for host in hosts {
                            host.close_browser(1);
                        }
                    }
                }
            }
        }
    }
}

fn post_media_ui(cmd: MediaUiCmd) {
    let mut task = RunMediaUiCmd::new(Arc::new(Mutex::new(Some(cmd))));
    let _ = post_task(ThreadId::UI, Some(&mut task));
}

fn run_sites_media_child(
    cli: &CompatCli,
    runtime_version: &str,
    main_args: Option<&MainArgs>,
) -> Result<Value> {
    let server = CompatHttpServer::start(&cli.fixtures_dir)?;
    let exe_dir = env::current_exe()?
        .parent()
        .context("missing exe dir")?
        .to_path_buf();
    let widevine_cdm_present =
        exe_dir.join("libwidevinecdm.so").exists() || exe_dir.join("WidevineCdm").exists();

    let switches = CompatSwitches {
        disable_extensions: false,
        ozone_platform: cli.ozone_platform.clone(),
        disable_gpu: cli.disable_gpu,
        extra_switches: Vec::new(),
    };
    let guard = CompatCefGuard::initialize(main_args, switches, None)?;

    let media_url = server.url("/media-webgl-pdf.html");
    let pdf_url = server.url("/sample.pdf");
    let rv = runtime_version.to_owned();

    let (res_tx, res_rx) = mpsc::channel::<Result<Value>>();
    let worker = thread::Builder::new()
        .name("compat-media-child".into())
        .spawn(move || {
            let res = drive_sites_media_child(&rv, &media_url, &pdf_url, widevine_cdm_present);
            post_media_ui(MediaUiCmd::ShutdownAll);
            let _ = res_tx.send(res);
        })
        .context("spawn media child worker")?;

    run_message_loop();
    let _ = worker.join();
    guard.shutdown();

    res_rx
        .recv_timeout(Duration::from_secs(5))
        .context("media child worker exited without result")?
}

fn drive_sites_media_child(
    runtime_version: &str,
    media_url: &str,
    pdf_url: &str,
    widevine_cdm_present: bool,
) -> Result<Value> {
    let cdp = Arc::new(Mutex::new(CdpBroker::default()));

    // Tab 1: media-webgl-pdf.html
    let (load1_tx, load1_rx) = mpsc::channel();
    let tab1 = Arc::new(MediaTabShared {
        width: MEDIA_VIEW_WIDTH,
        height: MEDIA_VIEW_HEIGHT,
        browser_id: AtomicI32::new(0),
        cdp: Arc::clone(&cdp),
        loaded_tx: Mutex::new(Some(load1_tx)),
        software_paints: AtomicU64::new(0),
        pdf_stats: Mutex::new(PdfPixelStats::default()),
        download_triggered: AtomicBool::new(false),
        download_suggested_name: Mutex::new(None),
        download_mime_type: Mutex::new(None),
    });
    let (c1_tx, c1_rx) = mpsc::channel();
    post_media_ui(MediaUiCmd::CreateTab {
        shared: Arc::clone(&tab1),
        url: media_url.to_owned(),
        reply: c1_tx,
    });
    let bid1 = c1_rx.recv_timeout(Duration::from_secs(15))??;
    let _ = load1_rx.recv_timeout(Duration::from_secs(15))?;

    let ready_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let ready = cdp_eval_json(
            bid1,
            &cdp,
            "window.__compatMediaReady === true",
            Duration::from_secs(3),
        )
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
        if ready {
            break;
        }
        ensure!(
            Instant::now() < ready_deadline,
            "timed out waiting for __compatMediaReady"
        );
        thread::sleep(Duration::from_millis(40));
    }
    let page_report = cdp_eval_json(
        bid1,
        &cdp,
        "window.__compatMediaReport",
        Duration::from_secs(5),
    )?;

    // Tab 2: Direct navigation to /sample.pdf
    let (load2_tx, load2_rx) = mpsc::channel();
    let tab2 = Arc::new(MediaTabShared {
        width: MEDIA_VIEW_WIDTH,
        height: MEDIA_VIEW_HEIGHT,
        browser_id: AtomicI32::new(0),
        cdp: Arc::clone(&cdp),
        loaded_tx: Mutex::new(Some(load2_tx)),
        software_paints: AtomicU64::new(0),
        pdf_stats: Mutex::new(PdfPixelStats::default()),
        download_triggered: AtomicBool::new(false),
        download_suggested_name: Mutex::new(None),
        download_mime_type: Mutex::new(None),
    });
    let (c2_tx, c2_rx) = mpsc::channel();
    post_media_ui(MediaUiCmd::CreateTab {
        shared: Arc::clone(&tab2),
        url: pdf_url.to_owned(),
        reply: c2_tx,
    });
    let bid2 = c2_rx.recv_timeout(Duration::from_secs(15))??;
    let pdf_loaded_url = load2_rx.recv_timeout(Duration::from_secs(10)).ok();

    // Wait up to 2.5s for Chromium PDF viewer extension to finish rasterizing sentinel pixels
    let pdf_deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < pdf_deadline {
        if tab2.download_triggered.load(Ordering::Relaxed) {
            break;
        }
        let st = tab2.pdf_stats.lock().unwrap().clone();
        if st.sentinel_blue_hits > 0 && st.sentinel_green_hits > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let pdf_dom = cdp_eval_json(
        bid2,
        &cdp,
        "({ contentType: document.contentType, href: location.href, hasEmbed: Boolean(document.querySelector('embed')), embedType: document.querySelector('embed')?.type || null })",
        Duration::from_secs(3),
    )
    .unwrap_or(Value::Null);
    let pdf_pixel_stats = tab2.pdf_stats.lock().unwrap().clone();
    let pdf_download_triggered = tab2.download_triggered.load(Ordering::Relaxed);
    let pdf_inline_rendered = !pdf_download_triggered
        && pdf_pixel_stats.paints > 0
        && (pdf_pixel_stats.sentinel_blue_hits > 0
            || pdf_pixel_stats.sentinel_green_hits > 0
            || pdf_pixel_stats.non_white_non_black_sampled > 100);

    // Check sandbox health on our own process tree
    let tree = ram_telemetry::collect_process_tree(std::process::id());
    let renderers: Vec<_> = tree
        .processes
        .iter()
        .filter(|p| p.role == ProcessRole::Renderer)
        .collect();
    let all_renderers_sandboxed =
        !renderers.is_empty() && renderers.iter().all(|p| p.sandbox.is_sandboxed_renderer());

    let webgl2_ok = page_report
        .pointer("/webgl2/triangle_rendered_ok")
        .and_then(|v| v.as_bool())
        == Some(true);
    let wasm_ok = page_report
        .pointer("/wasm_16k/add_ok")
        .and_then(|v| v.as_bool())
        == Some(true)
        && page_report
            .pointer("/wasm_16k/page_16k_boundary_ok")
            .and_then(|v| v.as_bool())
            == Some(true);
    let audio_ok = page_report
        .pointer("/audio/html_audio_wav/loaded_metadata")
        .and_then(|v| v.as_bool())
        == Some(true)
        && page_report
            .pointer("/audio/web_audio/wav_decoded_ok")
            .and_then(|v| v.as_bool())
            == Some(true)
        && page_report
            .pointer("/audio/web_audio/synth_ok")
            .and_then(|v| v.as_bool())
            == Some(true);
    let open_codecs_ok = !page_report
        .pointer("/codecs/html_video_can_play/vp9_webm/can_play")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
        && !page_report
            .pointer("/codecs/html_audio_can_play/opus_webm/can_play")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .is_empty()
        && page_report
            .pointer("/codecs/mse_is_type_supported/vp9_webm/supported")
            .and_then(|v| v.as_bool())
            == Some(true);

    // Note: Proprietary codecs (H.264/AAC) and Widevine DRM are recorded honestly,
    // NOT required for the open Chromium build probe to pass!
    let ok = webgl2_ok && wasm_ok && audio_ok && open_codecs_ok && all_renderers_sandboxed;

    Ok(json!({
        "runtime_version": runtime_version,
        "ok": ok,
        "all_renderers_sandboxed": all_renderers_sandboxed,
        "renderer_count": renderers.len(),
        "widevine_cdm_library_present_on_disk": widevine_cdm_present,
        "checks": {
            "webgl2_ok": webgl2_ok,
            "wasm_16k_ok": wasm_ok,
            "audio_wav_webaudio_ok": audio_ok,
            "open_codecs_vp9_opus_mse_ok": open_codecs_ok,
            "pdf_inline_rendered": pdf_inline_rendered,
        },
        "page_report": page_report,
        "pdf_direct": {
            "loaded_url": pdf_loaded_url,
            "dom": pdf_dom,
            "download_triggered": pdf_download_triggered,
            "download_suggested_name": tab2.download_suggested_name.lock().unwrap().clone(),
            "download_mime_type": tab2.download_mime_type.lock().unwrap().clone(),
            "pixel_stats": pdf_pixel_stats,
            "inline_rendered": pdf_inline_rendered,
        },
    }))
}

// --- `churn-worker`: Rapid start/stop disposable confined worker ---

fn run_churn_worker(cli: &CompatCli, main_args: Option<&MainArgs>) -> Result<Value> {
    let url = cli
        .worker_url
        .as_ref()
        .context("churn-worker requires --worker-url=<url>")?
        .clone();
    let home = PathBuf::from(env::var("HOME").context("missing HOME in churn-worker")?);
    let cache_dir = home.join("cef-cache");
    let switches = CompatSwitches {
        disable_extensions: true,
        ozone_platform: cli.ozone_platform.clone(),
        disable_gpu: cli.disable_gpu,
        extra_switches: Vec::new(),
    };
    let guard = CompatCefGuard::initialize(main_args, switches, Some(&cache_dir))?;

    let cdp = Arc::new(Mutex::new(CdpBroker::default()));
    let (load_tx, load_rx) = mpsc::channel();
    let tab = Arc::new(MediaTabShared {
        width: 480,
        height: 320,
        browser_id: AtomicI32::new(0),
        cdp: Arc::clone(&cdp),
        loaded_tx: Mutex::new(Some(load_tx)),
        software_paints: AtomicU64::new(0),
        pdf_stats: Mutex::new(PdfPixelStats::default()),
        download_triggered: AtomicBool::new(false),
        download_suggested_name: Mutex::new(None),
        download_mime_type: Mutex::new(None),
    });

    let tab_w = Arc::clone(&tab);
    let (res_tx, res_rx) = mpsc::channel::<Result<Value>>();
    let worker = thread::Builder::new()
        .name("compat-churn-worker".into())
        .spawn(move || {
            let res = (|| -> Result<Value> {
                let (tx, rx) = mpsc::channel();
                post_media_ui(MediaUiCmd::CreateTab {
                    shared: Arc::clone(&tab_w),
                    url,
                    reply: tx,
                });
                let bid = rx.recv_timeout(Duration::from_secs(15))??;
                let _ = load_rx.recv_timeout(Duration::from_secs(15))?;
                let ready = cdp_eval_json(
                    bid,
                    &tab_w.cdp,
                    "window.__workerReady === true",
                    Duration::from_secs(5),
                )?
                .as_bool()
                .unwrap_or(false);
                let deadline = Instant::now() + Duration::from_secs(5);
                while tab_w.software_paints.load(Ordering::Relaxed) == 0
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(15));
                }
                let paints = tab_w.software_paints.load(Ordering::Relaxed);
                let tree = ram_telemetry::collect_process_tree(std::process::id());
                let renderers: Vec<_> = tree
                    .processes
                    .iter()
                    .filter(|p| p.role == ProcessRole::Renderer)
                    .collect();
                let all_renderers_sandboxed = !renderers.is_empty()
                    && renderers.iter().all(|p| p.sandbox.is_sandboxed_renderer());
                Ok(json!({
                    "ok": ready && paints > 0 && tree.all_in_single_cgroup && all_renderers_sandboxed,
                    "pid": std::process::id(),
                    "ready": ready,
                    "paints": paints,
                    "all_in_single_cgroup": tree.all_in_single_cgroup,
                    "all_renderers_sandboxed": all_renderers_sandboxed,
                }))
            })();
            post_media_ui(MediaUiCmd::ShutdownAll);
            let _ = res_tx.send(res);
        })
        .context("spawn churn-worker driver")?;

    run_message_loop();
    let _ = worker.join();
    guard.shutdown();

    res_rx
        .recv_timeout(Duration::from_secs(5))
        .context("churn-worker exited without result")?
}
