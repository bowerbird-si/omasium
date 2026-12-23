//! Empirical Phase 3 RAM Engine Early Probes (`BWB-1462`: B1 + E1-E5) on pinned CEF 158.
//!
//! Invoked via `omasium-cef --probe-ram <case> [--json] [--json-out=<path>] [options]`.
//!
//! Architecture:
//! - CEF owns the main thread and runs `run_message_loop()` unblocked.
//! - All CEF refcounted objects (`Browser`, `Registration`, `RequestContext`) live strictly
//!   in a UI-thread-local registry and are dropped before `quit_message_loop()`.
//! - A dedicated worker thread drives probe steps, waits on channels with bounded deadlines,
//!   and collects `/proc` / cgroup / DRM fdinfo / zram telemetry strictly off the CEF UI thread.
//! - A deterministic local loopback HTTP server (`127.0.0.1`..`127.0.0.20`) serves realistic
//!   fixtures with real origins, cookies, `localStorage`, and Chromium Site Isolation — with
//!   zero external internet dependency.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use cef::*;
#[cfg(target_os = "linux")]
use omasium::gpu::{
    BorrowedDmaBufFrame, BorrowedDmaBufPlane, CropRect, GpuFrameProducer, PixelFormat,
    open_fd_count,
};
use omasium::ram_telemetry::{
    self, CpuUsageSample, ProcessRole, RamTelemetrySnapshot, TelemetryDelta,
};
use serde::Serialize;

use super::pages;

const JOURNAL_HTML: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../fixtures/journal.html"
));

const DEFAULT_WIDTH: i32 = 1280;
const DEFAULT_HEIGHT: i32 = 800;
const DEFAULT_SCALE: f32 = 1.0;
const DEFAULT_POOL_SLOTS: usize = 3;

/// Returns true if the requested `--probe-ram` subcommand must run BEFORE `cef::initialize()`.
pub fn is_pre_init_case() -> bool {
    env::args().nth(2).as_deref() == Some("e5")
}

/// Returns true if `--json` was requested for `--probe-ram`, so diagnostic preamble
/// should be directed to stderr instead of stdout.
pub fn wants_json_stdout() -> bool {
    env::args().any(|a| a == "--json")
}

#[derive(Clone, Debug)]
struct ProbeOptions {
    case: String,
    json_stdout: bool,
    json_out: Option<PathBuf>,
    width: i32,
    height: i32,
    scale: f32,
    settle_ms: u64,
    cpu_window_ms: u64,
    accelerated: bool,
    origin_mode: String,
    variant: String,
    use_localhost: bool,
    attach_cdp_before: bool,
    worker_label: String,
    hide_after_ms: Option<u64>,
    long_settle_ms: Option<u64>,
    b1_tabs: Vec<usize>,
}

impl ProbeOptions {
    fn from_env() -> Result<Self> {
        let case = env::args()
            .nth(2)
            .context("missing --probe-ram <case> (expected: b1, e1, e2, e3, e4, e5, e5-worker)")?;
        let mut opts = Self {
            case,
            json_stdout: false,
            json_out: None,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            scale: DEFAULT_SCALE,
            settle_ms: 2_500,
            cpu_window_ms: 1_500,
            accelerated: false,
            origin_mode: "distinct".to_owned(),
            variant: "default".to_owned(),
            use_localhost: false,
            attach_cdp_before: false,
            worker_label: "default".to_owned(),
            hide_after_ms: None,
            long_settle_ms: None,
            b1_tabs: vec![1, 5, 20],
        };
        for arg in env::args().skip(3) {
            if arg == "--json" {
                opts.json_stdout = true;
            } else if let Some(v) = arg.strip_prefix("--json-out=") {
                opts.json_out = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--width=") {
                opts.width = v.parse().context("invalid --width")?;
            } else if let Some(v) = arg.strip_prefix("--height=") {
                opts.height = v.parse().context("invalid --height")?;
            } else if let Some(v) = arg.strip_prefix("--scale=") {
                opts.scale = v.parse().context("invalid --scale")?;
            } else if let Some(v) = arg.strip_prefix("--settle-ms=") {
                opts.settle_ms = v.parse().context("invalid --settle-ms")?;
            } else if let Some(v) = arg.strip_prefix("--cpu-window-ms=") {
                opts.cpu_window_ms = v.parse().context("invalid --cpu-window-ms")?;
            } else if arg == "--accelerated" {
                opts.accelerated = true;
            } else if let Some(v) = arg.strip_prefix("--origin-mode=") {
                opts.origin_mode = v.to_owned();
            } else if let Some(v) = arg.strip_prefix("--variant=") {
                opts.variant = v.to_owned();
            } else if arg == "--use-localhost" {
                opts.use_localhost = true;
            } else if arg == "--attach-cdp-before" {
                opts.attach_cdp_before = true;
            } else if let Some(v) = arg.strip_prefix("--worker-label=") {
                opts.worker_label = v.to_owned();
            } else if let Some(v) = arg.strip_prefix("--hide-after-ms=") {
                opts.hide_after_ms = Some(v.parse().context("invalid --hide-after-ms")?);
            } else if let Some(v) = arg.strip_prefix("--long-settle-ms=") {
                opts.long_settle_ms = Some(v.parse().context("invalid --long-settle-ms")?);
            } else if let Some(v) = arg.strip_prefix("--tabs=") {
                let parsed: Result<Vec<usize>, _> = v
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse::<usize>())
                    .collect();
                opts.b1_tabs = parsed.context("invalid --tabs (expected comma-separated ints)")?;
            }
        }
        ensure!(
            opts.width >= 320 && opts.height >= 240,
            "viewport too small"
        );
        Ok(opts)
    }
}

// ============================================================================
// Deterministic local loopback HTTP fixture server (127.0.0.1 .. 127.0.0.N)
// ============================================================================

struct LocalFixtureServer {
    origins: Vec<String>,
    shutdown: Arc<AtomicBool>,
    wake_addrs: Vec<String>,
    threads: Vec<thread::JoinHandle<()>>,
}

impl LocalFixtureServer {
    fn start(origin_count: usize) -> Result<Self> {
        let count = origin_count.clamp(1, 24);
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut origins = Vec::with_capacity(count);
        let mut wake_addrs = Vec::with_capacity(count);
        let mut threads = Vec::with_capacity(count);

        for i in 1..=count {
            let bind_ip = format!("127.0.0.{i}");
            let listener = TcpListener::bind((bind_ip.as_str(), 0)).with_context(|| {
                format!("failed to bind loopback fixture listener on {bind_ip}")
            })?;
            let addr = listener.local_addr()?;
            let origin = format!("http://{bind_ip}:{}", addr.port());
            let wake_addr = format!("{bind_ip}:{}", addr.port());
            let stop = shutdown.clone();
            let handle = thread::Builder::new()
                .name(format!("ram-probe-http-{i}"))
                .spawn(move || {
                    for stream in listener.incoming() {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let Ok(stream) = stream else { continue };
                        let _ = handle_http_connection(stream);
                    }
                })
                .context("failed to spawn fixture HTTP thread")?;
            origins.push(origin);
            wake_addrs.push(wake_addr);
            threads.push(handle);
        }

        Ok(Self {
            origins,
            shutdown,
            wake_addrs,
            threads,
        })
    }

    fn origin(&self, idx: usize) -> &str {
        &self.origins[idx % self.origins.len()]
    }

    fn url_with_host(&self, origin_idx: usize, host_override: Option<&str>, path: &str) -> String {
        let base = self.origin(origin_idx);
        if let Some(host) = host_override
            && let Some(port) = base.rsplit_once(':').map(|(_, p)| p)
        {
            format!("http://{host}:{port}{path}")
        } else {
            format!("{base}{path}")
        }
    }

    fn url(&self, origin_idx: usize, path: &str) -> String {
        self.url_with_host(origin_idx, None, path)
    }
}

impl Drop for LocalFixtureServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        for addr in &self.wake_addrs {
            let _ = TcpStream::connect(addr);
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn handle_http_connection(mut stream: TcpStream) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf)?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let path = req
        .lines()
        .next()
        .and_then(|line| line.split_ascii_whitespace().nth(1))
        .unwrap_or("/");

    let (status, content_type, body): (&str, &str, Vec<u8>) = if path == "/journal" {
        ("200 OK", "text/html; charset=utf-8", JOURNAL_HTML.to_vec())
    } else if path.starts_with("/tab/") {
        let id = path.trim_start_matches("/tab/");
        (
            "200 OK",
            "text/html; charset=utf-8",
            fixture_tab_html(id).into_bytes(),
        )
    } else if path.starts_with("/e1-target") {
        (
            "200 OK",
            "text/html; charset=utf-8",
            fixture_e1_target_html().into_bytes(),
        )
    } else if path.starts_with("/e1-sibling") {
        (
            "200 OK",
            "text/html; charset=utf-8",
            fixture_e1_sibling_html().into_bytes(),
        )
    } else if path.starts_with("/e2-heavy/") {
        let id = path.trim_start_matches("/e2-heavy/");
        (
            "200 OK",
            "text/html; charset=utf-8",
            fixture_e2_heavy_html(id).into_bytes(),
        )
    } else if path.starts_with("/e2-bfcache-prev/") {
        let id = path.trim_start_matches("/e2-bfcache-prev/");
        (
            "200 OK",
            "text/html; charset=utf-8",
            fixture_e2_bfcache_prev_html(id).into_bytes(),
        )
    } else if path.starts_with("/e3-profile")
        || path.starts_with("/same/")
        || path.starts_with("/cross/")
    {
        (
            "200 OK",
            "text/html; charset=utf-8",
            fixture_e3_page_html(path).into_bytes(),
        )
    } else if path.starts_with("/e4-animated/") {
        let id = path.trim_start_matches("/e4-animated/");
        (
            "200 OK",
            "text/html; charset=utf-8",
            fixture_e4_animated_html(id).into_bytes(),
        )
    } else if path.starts_with("/worker") {
        (
            "200 OK",
            "text/html; charset=utf-8",
            fixture_worker_html().into_bytes(),
        )
    } else if path == "/favicon.ico" {
        ("204 No Content", "image/x-icon", Vec::new())
    } else {
        (
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found".to_vec(),
        )
    };

    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

fn fixture_tab_html(id: &str) -> String {
    let mut cards = String::with_capacity(16_384);
    for i in 0..120 {
        cards.push_str(&format!(
            "<section class=\"card\"><h3>Entry {id}-{i}</h3><p>Deterministic local article block {i} measuring realistic DOM layout, text shaping, and steady-state idle Chromium renderer memory on Asahi 16 KiB pages.</p></section>"
        ));
    }
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Omasium Tab {id}</title>
<style>
body{{margin:0;padding:24px;background:#f6f3eb;color:#213b35;font:16px/1.5 system-ui,sans-serif}}
.grid{{display:grid;grid-template-columns:repeat(3,1fr);gap:12px}}
.card{{background:#fffdf6;border:1px solid #c8cec2;border-radius:6px;padding:12px}}
</style></head>
<body><h1>Omasium Local Fixture Tab {id}</h1>
<div class="grid">{cards}</div>
<script>
window.__tabId = {id_json};
window.__state = new Uint8Array(1024 * 1024);
for (let i = 0; i < window.__state.length; i += 4096) window.__state[i] = (i & 0xff);
</script></body></html>"#,
        id_json = serde_json::to_string(id).unwrap_or_else(|_| "\"0\"".into())
    )
}

fn fixture_e1_target_html() -> String {
    r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>E1 Lifecycle Target</title>
<style>
body{margin:0;padding:28px;background:#f6f3eb;color:#1d3530;font:16px/1.5 system-ui,sans-serif}
input,textarea{display:block;width:100%;max-width:640px;padding:10px;margin:8px 0 16px;font:15px monospace}
.badge{display:inline-block;padding:4px 10px;border-radius:4px;background:#21594c;color:#fff}
</style></head>
<body>
<h1>E1 Lifecycle Probe Target <span class="badge" id="status">active</span></h1>
<form id="draft-form">
  <label>Draft Title<input id="draft-title" type="text" value=""></label>
  <label>Draft Body<textarea id="draft-body" rows="4"></textarea></label>
</form>
<canvas id="c" width="512" height="256"></canvas>
<script>
window.__omasiumSentinel = { token: "alive-e1-42", bornAt: performance.now() };
window.__events = [];
window.__timerTicks = 0;
window.__rafTicks = 0;
// Allocate 24 MiB dirty JS typed array so freeze/thaw memory behavior is observable.
window.__payload = new Uint8Array(24 * 1024 * 1024);
for (let i = 0; i < window.__payload.length; i += 4096) {
  window.__payload[i] = (i >> 12) & 0xff;
}
document.getElementById('draft-title').value = "Omasium E1 Draft Title — 16KiB Asahi";
document.getElementById('draft-body').value = "Unsaved draft paragraph 1.\nPreserved across T2 hide + T3 CDP freeze.";
document.addEventListener('visibilitychange', () => {
  window.__events.push('visibilitychange:' + document.visibilityState);
});
document.addEventListener('freeze', () => {
  window.__events.push('freeze');
});
document.addEventListener('resume', () => {
  window.__events.push('resume');
});
setInterval(() => {
  window.__timerTicks += 1;
}, 100);
const ctx = document.getElementById('c').getContext('2d');
function frame() {
  window.__rafTicks += 1;
  ctx.fillStyle = (window.__rafTicks % 2 === 0) ? '#21594c' : '#2f7a68';
  ctx.fillRect(0, 0, 512, 256);
  ctx.fillStyle = '#f6f3eb';
  ctx.fillRect((window.__rafTicks * 7) % 480, 96, 32, 64);
  requestAnimationFrame(frame);
}
requestAnimationFrame(frame);
</script></body></html>"#
        .to_owned()
}

fn fixture_e1_sibling_html() -> String {
    r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>E1 Same-Site Sibling</title></head>
<body style="background:#eef2ec;color:#1d3530;font:16px system-ui">
<h1>E1 Sibling Heartbeat</h1>
<div id="ticks">0</div>
<script>
window.__siblingSentinel = "sibling-ok";
window.__siblingTicks = 0;
setInterval(() => {
  window.__siblingTicks += 1;
  document.getElementById('ticks').textContent = String(window.__siblingTicks);
}, 100);
</script></body></html>"#
        .to_owned()
}

fn fixture_e2_bfcache_prev_html(id: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>E2 BFCache Prev {id}</title></head>
<body style="background:#f6f3eb"><h1>BFCache Seed {id}</h1>
<script>
window.__prevPayload = new Uint8Array(8 * 1024 * 1024);
for (let i = 0; i < window.__prevPayload.length; i += 4096) window.__prevPayload[i] = 7;
</script></body></html>"#
    )
}

fn fixture_e2_heavy_html(id: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>E2 Pressure Tab {id}</title></head>
<body style="background:#f6f3eb;color:#1d3530;font:15px system-ui">
<h1>E2 Memory Pressure Target {id}</h1>
<input id="e2-input" value="survives-pressure-{id}">
<canvas id="big" width="1024" height="1024"></canvas>
<script>
window.__e2Sentinel = "e2-intact-{id}";
// Allocate 16 MiB retained + 16 MiB garbage/reclaimable objects to test V8/Blink pressure response.
window.__retained = new Uint8Array(16 * 1024 * 1024);
for (let i = 0; i < window.__retained.length; i += 4096) window.__retained[i] = 0x5a;
let temp = [];
for (let i = 0; i < 64; i++) {{
  const chunk = new Uint8Array(256 * 1024);
  chunk.fill(i);
  temp.push(chunk);
}}
temp = null;
const c = document.getElementById('big').getContext('2d');
const grad = c.createLinearGradient(0, 0, 1024, 1024);
grad.addColorStop(0, '#175b51');
grad.addColorStop(1, '#db643e');
c.fillStyle = grad;
c.fillRect(0, 0, 1024, 1024);
</script></body></html>"#
    )
}

fn fixture_e3_page_html(path: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>E3 {path}</title></head>
<body style="background:#f6f3eb;color:#1d3530;font:15px system-ui">
<h1>E3 Process Model Page: {path}</h1>
<script>
window.__e3Path = {path_json};
window.__e3Buf = new Uint8Array(2 * 1024 * 1024);
for (let i = 0; i < window.__e3Buf.length; i += 4096) window.__e3Buf[i] = 3;
</script></body></html>"#,
        path_json = serde_json::to_string(path).unwrap_or_else(|_| "\"/\"".into())
    )
}

fn fixture_e4_animated_html(id: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>E4 Surface View {id}</title>
<style>html,body{{margin:0;padding:0;width:100%;height:100%;overflow:hidden;background:#10221f}}canvas{{display:block;width:100%;height:100%}}</style>
</head><body>
<canvas id="anim" width="1280" height="800"></canvas>
<script>
const canvas = document.getElementById('anim');
const ctx = canvas.getContext('2d');
let n = 0;
function tick() {{
  n += 1;
  ctx.fillStyle = '#15342e';
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  ctx.fillStyle = '#7cc08e';
  ctx.fillRect((n * 11) % (canvas.width - 120), 220, 120, 360);
  ctx.fillStyle = '#f6f3eb';
  ctx.font = 'bold 42px monospace';
  ctx.fillText('E4 VIEW {id} FRAME ' + n, 48, 96);
  requestAnimationFrame(tick);
}}
requestAnimationFrame(tick);
</script></body></html>"#
    )
}

fn fixture_worker_html() -> String {
    r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>E5 External Worker Fixture</title>
<style>body{margin:0;padding:24px;background:#f6f3eb;color:#213b35;font:16px/1.5 system-ui}</style>
</head><body>
<h1>Omasium External Agent Worker</h1>
<input id="worker-input" value="ready">
<p>Deterministic single-page automation target verifying minimum external worker memory floor and sandbox isolation.</p>
<script>window.__workerReady = true;</script>
</body></html>"#
        .to_owned()
}

// ============================================================================
// UI-thread CEF view host & CDP dispatcher (all CEF refs live strictly on UI thread)
// ============================================================================

struct ViewShared {
    view_key: usize,
    width: i32,
    height: i32,
    scale: f32,
    browser_id: AtomicI32,
    loaded: AtomicBool,
    software_paints: AtomicU64,
    accelerated_paints: AtomicU64,
    gpu_copies: AtomicU64,
    gpu_copy_errors: AtomicU64,
    last_allocation_bytes: AtomicU64,
    load_notify: Mutex<Option<mpsc::Sender<()>>>,
    next_paint_notify: Mutex<Option<mpsc::Sender<Instant>>>,
    #[cfg(target_os = "linux")]
    gpu_producer: Mutex<Option<GpuFrameProducer>>,
}

impl ViewShared {
    fn new(
        view_key: usize,
        width: i32,
        height: i32,
        scale: f32,
        load_tx: mpsc::Sender<()>,
        #[cfg(target_os = "linux")] gpu_producer: Option<GpuFrameProducer>,
    ) -> Arc<Self> {
        Arc::new(Self {
            view_key,
            width,
            height,
            scale,
            browser_id: AtomicI32::new(0),
            loaded: AtomicBool::new(false),
            software_paints: AtomicU64::new(0),
            accelerated_paints: AtomicU64::new(0),
            gpu_copies: AtomicU64::new(0),
            gpu_copy_errors: AtomicU64::new(0),
            last_allocation_bytes: AtomicU64::new(0),
            load_notify: Mutex::new(Some(load_tx)),
            next_paint_notify: Mutex::new(None),
            #[cfg(target_os = "linux")]
            gpu_producer: Mutex::new(gpu_producer),
        })
    }

    fn total_paints(&self) -> u64 {
        self.software_paints
            .load(Ordering::Relaxed)
            .saturating_add(self.accelerated_paints.load(Ordering::Relaxed))
    }

    fn arm_next_paint(&self) -> mpsc::Receiver<Instant> {
        let (tx, rx) = mpsc::channel();
        *self.next_paint_notify.lock().unwrap() = Some(tx);
        rx
    }

    fn notify_paint(&self) {
        if let Some(tx) = self.next_paint_notify.lock().unwrap().take() {
            let _ = tx.send(Instant::now());
        }
    }

    #[cfg(target_os = "linux")]
    fn retire_gpu_pool(&self) -> (usize, u64) {
        let mut guard = self.gpu_producer.lock().unwrap();
        let alloc = self.last_allocation_bytes.swap(0, Ordering::Relaxed);
        if let Some(mut prod) = guard.take() {
            let stats = prod.resource_stats();
            prod.release_all_slots();
            drop(prod);
            (
                stats.pool.capacity,
                alloc.saturating_mul(DEFAULT_POOL_SLOTS as u64),
            )
        } else {
            (0, 0)
        }
    }

    #[cfg(target_os = "linux")]
    fn reinstall_gpu_pool(&self) -> Result<()> {
        let prod = GpuFrameProducer::new(DEFAULT_POOL_SLOTS)
            .context("failed to recreate GpuFrameProducer on reveal")?;
        *self.gpu_producer.lock().unwrap() = Some(prod);
        Ok(())
    }
}

#[derive(Debug)]
struct CdpReply {
    success: bool,
    payload: serde_json::Value,
    received_at: Instant,
}

#[derive(Default)]
struct CdpBroker {
    next_id: i32,
    pending: HashMap<(i32, i32), mpsc::Sender<CdpReply>>,
}

impl CdpBroker {
    fn alloc_id(&mut self, browser_id: i32, tx: mpsc::Sender<CdpReply>) -> i32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.pending.insert((browser_id, id), tx);
        id
    }

    fn complete(&mut self, browser_id: i32, message_id: i32, success: bool, bytes: Option<&[u8]>) {
        if let Some(tx) = self.pending.remove(&(browser_id, message_id)) {
            let payload = bytes
                .and_then(|b| serde_json::from_slice(b).ok())
                .unwrap_or(serde_json::Value::Null);
            let _ = tx.send(CdpReply {
                success,
                payload,
                received_at: Instant::now(),
            });
        }
    }
}

#[derive(Default)]
struct UiRegistry {
    views: HashMap<usize, i32>,
    browsers: HashMap<i32, Browser>,
    cdp_registrations: HashMap<i32, Registration>,
    request_contexts: HashMap<String, RequestContext>,
    shutting_down: bool,
}

thread_local! {
    static UI_REGISTRY: RefCell<UiRegistry> = RefCell::new(UiRegistry::default());
}

wrap_client! {
    struct ProbeClient {
        view: Arc<ViewShared>,
        cdp: Arc<Mutex<CdpBroker>>,
    }
    impl Client {
        fn render_handler(&self) -> Option<RenderHandler> {
            Some(ProbeRenderHandler::new(self.view.clone()))
        }
        fn load_handler(&self) -> Option<LoadHandler> {
            Some(ProbeLoadHandler::new(self.view.clone()))
        }
        fn life_span_handler(&self) -> Option<LifeSpanHandler> {
            Some(ProbeLifeSpanHandler::new(self.view.clone()))
        }
    }
}

wrap_render_handler! {
    struct ProbeRenderHandler {
        view: Arc<ViewShared>,
    }
    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                *rect = Rect {
                    width: self.view.width,
                    height: self.view.height,
                    ..Default::default()
                };
            }
        }

        fn screen_info(&self, _browser: Option<&mut Browser>, info: Option<&mut ScreenInfo>) -> i32 {
            let Some(info) = info else { return 0 };
            let screen = Rect {
                width: self.view.width,
                height: self.view.height,
                ..Default::default()
            };
            info.device_scale_factor = self.view.scale;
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
            _buffer: *const u8,
            _width: i32,
            _height: i32,
        ) {
            if kind == PaintElementType::VIEW {
                self.view.software_paints.fetch_add(1, Ordering::Relaxed);
                self.view.notify_paint();
            }
        }

        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            kind: PaintElementType,
            _dirty: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            if kind != PaintElementType::VIEW {
                return;
            }
            self.view.accelerated_paints.fetch_add(1, Ordering::Relaxed);
            #[cfg(target_os = "linux")]
            if let Some(info) = info {
                let mut prod_guard = self.view.gpu_producer.lock().unwrap();
                if let Some(producer) = prod_guard.as_mut()
                    && let (Ok(cw), Ok(ch), Ok(vx), Ok(vy), Ok(vw), Ok(vh)) = (
                        u32::try_from(info.extra.coded_size.width),
                        u32::try_from(info.extra.coded_size.height),
                        u32::try_from(info.extra.visible_rect.x),
                        u32::try_from(info.extra.visible_rect.y),
                        u32::try_from(info.extra.visible_rect.width),
                        u32::try_from(info.extra.visible_rect.height),
                    )
                    && cw > 0
                    && ch > 0
                    && vw > 0
                    && vh > 0
                    && info.format == ColorType::BGRA_8888
                {
                    let mut extra_planes = [None; 3];
                    let n = info.plane_count.clamp(0, info.planes.len() as i32) as usize;
                    for idx in 1..n.min(4) {
                        let p = &info.planes[idx];
                        extra_planes[idx - 1] = Some(BorrowedDmaBufPlane {
                            fd: p.fd,
                            offset: p.offset,
                            stride: p.stride,
                            size: p.size,
                        });
                    }
                    let borrowed = BorrowedDmaBufFrame {
                        format: PixelFormat::Bgra8888,
                        coded_width: cw,
                        coded_height: ch,
                        visible_rect: CropRect {
                            x: vx,
                            y: vy,
                            width: vw,
                            height: vh,
                        },
                        modifier: info.modifier,
                        plane_count: info.plane_count,
                        plane: BorrowedDmaBufPlane {
                            fd: info.planes[0].fd,
                            offset: info.planes[0].offset,
                            stride: info.planes[0].stride,
                            size: info.planes[0].size,
                        },
                        extra_planes,
                    };
                    match producer.copy_from_borrowed(&borrowed) {
                        Ok(published) => {
                            self.view.gpu_copies.fetch_add(1, Ordering::Relaxed);
                            self.view
                                .last_allocation_bytes
                                .store(published.layout.allocation_size, Ordering::Relaxed);
                        }
                        Err(_) => {
                            self.view.gpu_copy_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            self.view.notify_paint();
        }
    }
}

wrap_load_handler! {
    struct ProbeLoadHandler {
        view: Arc<ViewShared>,
    }
    impl LoadHandler {
        fn on_load_end(&self, _browser: Option<&mut Browser>, frame: Option<&mut Frame>, _status: i32) {
            if frame.is_some_and(|f| f.is_main() != 0) {
                self.view.loaded.store(true, Ordering::Relaxed);
                if let Some(tx) = self.view.load_notify.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
        }
    }
}

wrap_life_span_handler! {
    struct ProbeLifeSpanHandler {
        view: Arc<ViewShared>,
    }
    impl LifeSpanHandler {
        fn on_before_close(&self, browser: Option<&mut Browser>) {
            let closed_id = browser
                .map(|b| b.identifier())
                .unwrap_or_else(|| self.view.browser_id.load(Ordering::Relaxed));
            #[cfg(target_os = "linux")]
            {
                let _ = self.view.retire_gpu_pool();
            }
            UI_REGISTRY.with(|reg| {
                let mut r = reg.borrow_mut();
                r.cdp_registrations.remove(&closed_id);
                r.browsers.remove(&closed_id);
                r.views.retain(|_, &mut bid| bid != closed_id);
                if r.shutting_down && r.browsers.is_empty() {
                    r.request_contexts.clear();
                    quit_message_loop();
                }
            });
        }
    }
}

wrap_dev_tools_message_observer! {
    struct ProbeCdpObserver {
        cdp: Arc<Mutex<CdpBroker>>,
    }
    impl DevToolsMessageObserver {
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

enum UiAction {
    CreateContext {
        name: String,
        cache_path: Option<PathBuf>,
        reply: mpsc::Sender<Result<ContextMeta>>,
    },
    CompareContexts {
        a: String,
        b: String,
        reply: mpsc::Sender<Result<(bool, bool)>>,
    },
    CreateView {
        view: Arc<ViewShared>,
        url: String,
        context_name: Option<String>,
        shared_texture: bool,
        frame_rate: i32,
        attach_cdp: bool,
        cdp: Arc<Mutex<CdpBroker>>,
        reply: mpsc::Sender<Result<i32>>,
    },
    AttachCdp {
        browser_id: i32,
        cdp: Arc<Mutex<CdpBroker>>,
        reply: mpsc::Sender<Result<()>>,
    },
    WasHidden {
        browser_id: i32,
        hidden: bool,
        reply: mpsc::Sender<Result<()>>,
    },
    Invalidate {
        browser_id: i32,
        reply: mpsc::Sender<Result<()>>,
    },
    Navigate {
        browser_id: i32,
        url: String,
        reply: mpsc::Sender<Result<()>>,
    },
    GoBack {
        browser_id: i32,
        reply: mpsc::Sender<Result<()>>,
    },
    SendCdp {
        browser_id: i32,
        method: String,
        params: serde_json::Value,
        cdp: Arc<Mutex<CdpBroker>>,
        reply: mpsc::Sender<Result<mpsc::Receiver<CdpReply>>>,
    },
    ShutdownAll,
}

#[derive(Clone, Debug, Serialize)]
struct ContextMeta {
    name: String,
    requested_cache_path: Option<String>,
    effective_cache_path: String,
    is_global: bool,
}

wrap_task! {
    struct RunUiAction {
        action: Arc<Mutex<Option<UiAction>>>,
    }
    impl Task {
        fn execute(&self) {
            let Some(action) = self.action.lock().unwrap().take() else { return };
            match action {
                UiAction::CreateContext { name, cache_path, reply } => {
                    let res = (|| -> Result<ContextMeta> {
                        let mut settings = RequestContextSettings::default();
                        let requested = cache_path.as_ref().map(|p| p.to_string_lossy().into_owned());
                        if let Some(ref p) = requested {
                            fs::create_dir_all(p)
                                .with_context(|| format!("failed to create profile dir {p}"))?;
                            settings.cache_path = p.as_str().into();
                        }
                        let ctx = request_context_create_context(Some(&settings), None)
                            .ok_or_else(|| anyhow!("request_context_create_context returned None for {name}"))?;
                        let effective = CefString::from(&ctx.cache_path()).to_string();
                        let is_global = ctx.is_global() != 0;
                        UI_REGISTRY.with(|reg| {
                            reg.borrow_mut().request_contexts.insert(name.clone(), ctx);
                        });
                        Ok(ContextMeta {
                            name,
                            requested_cache_path: requested,
                            effective_cache_path: effective,
                            is_global,
                        })
                    })();
                    let _ = reply.send(res);
                }
                UiAction::CompareContexts { a, b, reply } => {
                    let res = (|| -> Result<(bool, bool)> {
                        let (ca, mut cb) = UI_REGISTRY.with(|reg| {
                            let r = reg.borrow();
                            let ca = r
                                .request_contexts
                                .get(&a)
                                .cloned()
                                .ok_or_else(|| anyhow!("missing context {a}"))?;
                            let cb = r
                                .request_contexts
                                .get(&b)
                                .cloned()
                                .ok_or_else(|| anyhow!("missing context {b}"))?;
                            Ok::<_, anyhow::Error>((ca, cb))
                        })?;
                        let is_same = ca.is_same(Some(&mut cb)) != 0;
                        let is_sharing = ca.is_sharing_with(Some(&mut cb)) != 0;
                        Ok((is_same, is_sharing))
                    })();
                    let _ = reply.send(res);
                }
                UiAction::CreateView {
                    view,
                    url,
                    context_name,
                    shared_texture,
                    frame_rate,
                    attach_cdp,
                    cdp,
                    reply,
                } => {
                    let res = (|| -> Result<i32> {
                        let mut ctx_opt = match context_name {
                            Some(ref name) => UI_REGISTRY.with(|reg| {
                                reg.borrow()
                                    .request_contexts
                                    .get(name)
                                    .cloned()
                                    .ok_or_else(|| anyhow!("unknown request context {name}"))
                            })?,
                            None => {
                                // Use global context (None passed to create_browser_sync)
                                let mut client = ProbeClient::new(view.clone(), cdp.clone());
                                let mut winfo = WindowInfo::default().set_as_windowless(0);
                                winfo.shared_texture_enabled = i32::from(shared_texture);
                                let bsettings = BrowserSettings {
                                    windowless_frame_rate: frame_rate,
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
                                .context("browser_host_create_browser_sync returned None")?;
                                let bid = browser.identifier();
                                view.browser_id.store(bid, Ordering::Relaxed);
                                if let Some(host) = browser.host() {
                                    host.notify_screen_info_changed();
                                    if attach_cdp {
                                        let mut obs = ProbeCdpObserver::new(cdp.clone());
                                        if let Some(reg) = host.add_dev_tools_message_observer(Some(&mut obs)) {
                                            UI_REGISTRY.with(|r| {
                                                r.borrow_mut().cdp_registrations.insert(bid, reg);
                                            });
                                        }
                                    }
                                }
                                UI_REGISTRY.with(|r| {
                                    let mut reg = r.borrow_mut();
                                    reg.views.insert(view.view_key, bid);
                                    reg.browsers.insert(bid, browser);
                                });
                                return Ok(bid);
                            }
                        };
                        let mut client = ProbeClient::new(view.clone(), cdp.clone());
                        let mut winfo = WindowInfo::default().set_as_windowless(0);
                        winfo.shared_texture_enabled = i32::from(shared_texture);
                        let bsettings = BrowserSettings {
                            windowless_frame_rate: frame_rate,
                            ..Default::default()
                        };
                        let browser = browser_host_create_browser_sync(
                            Some(&winfo),
                            Some(&mut client),
                            Some(&url.as_str().into()),
                            Some(&bsettings),
                            None,
                            Some(&mut ctx_opt),
                        )
                        .context("browser_host_create_browser_sync with RequestContext returned None")?;
                        let bid = browser.identifier();
                        view.browser_id.store(bid, Ordering::Relaxed);
                        if let Some(host) = browser.host() {
                            host.notify_screen_info_changed();
                            if attach_cdp {
                                let mut obs = ProbeCdpObserver::new(cdp.clone());
                                if let Some(reg) = host.add_dev_tools_message_observer(Some(&mut obs)) {
                                    UI_REGISTRY.with(|r| {
                                        r.borrow_mut().cdp_registrations.insert(bid, reg);
                                    });
                                }
                            }
                        }
                        UI_REGISTRY.with(|r| {
                            let mut reg = r.borrow_mut();
                            reg.views.insert(view.view_key, bid);
                            reg.browsers.insert(bid, browser);
                        });
                        Ok(bid)
                    })();
                    let _ = reply.send(res);
                }
                UiAction::AttachCdp { browser_id, cdp, reply } => {
                    let res = (|| -> Result<()> {
                        let browser_opt = UI_REGISTRY.with(|reg| {
                            let r = reg.borrow();
                            if r.cdp_registrations.contains_key(&browser_id) {
                                return Ok::<_, anyhow::Error>(None);
                            }
                            let browser = r
                                .browsers
                                .get(&browser_id)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {browser_id}"))?;
                            Ok(Some(browser))
                        })?;
                        let Some(browser) = browser_opt else { return Ok(()) };
                        let host = browser.host().context("missing host")?;
                        let mut obs = ProbeCdpObserver::new(cdp);
                        let registration = host
                            .add_dev_tools_message_observer(Some(&mut obs))
                            .context("add_dev_tools_message_observer returned None")?;
                        UI_REGISTRY.with(|reg| {
                            reg.borrow_mut().cdp_registrations.insert(browser_id, registration);
                        });
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                UiAction::WasHidden { browser_id, hidden, reply } => {
                    let res = (|| -> Result<()> {
                        let browser = UI_REGISTRY.with(|reg| {
                            reg.borrow()
                                .browsers
                                .get(&browser_id)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {browser_id}"))
                        })?;
                        let host = browser.host().context("missing host")?;
                        host.was_hidden(i32::from(hidden));
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                UiAction::Invalidate { browser_id, reply } => {
                    let res = (|| -> Result<()> {
                        let browser = UI_REGISTRY.with(|reg| {
                            reg.borrow()
                                .browsers
                                .get(&browser_id)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {browser_id}"))
                        })?;
                        let host = browser.host().context("missing host")?;
                        host.invalidate(PaintElementType::VIEW);
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                UiAction::Navigate { browser_id, url, reply } => {
                    let res = (|| -> Result<()> {
                        let browser = UI_REGISTRY.with(|reg| {
                            reg.borrow()
                                .browsers
                                .get(&browser_id)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {browser_id}"))
                        })?;
                        let frame = browser.main_frame().context("missing main frame")?;
                        frame.load_url(Some(&url.as_str().into()));
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                UiAction::GoBack { browser_id, reply } => {
                    let res = (|| -> Result<()> {
                        let browser = UI_REGISTRY.with(|reg| {
                            reg.borrow()
                                .browsers
                                .get(&browser_id)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {browser_id}"))
                        })?;
                        browser.go_back();
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                UiAction::SendCdp { browser_id, method, params, cdp, reply } => {
                    let res = (|| -> Result<mpsc::Receiver<CdpReply>> {
                        let (browser, needs_observer) = UI_REGISTRY.with(|reg| {
                            let r = reg.borrow();
                            let browser = r
                                .browsers
                                .get(&browser_id)
                                .cloned()
                                .ok_or_else(|| anyhow!("unknown browser {browser_id}"))?;
                            let needs_obs = !r.cdp_registrations.contains_key(&browser_id);
                            Ok::<_, anyhow::Error>((browser, needs_obs))
                        })?;
                        let host = browser.host().context("missing host")?;
                        if needs_observer {
                            let mut obs = ProbeCdpObserver::new(cdp.clone());
                            if let Some(registration) = host.add_dev_tools_message_observer(Some(&mut obs)) {
                                UI_REGISTRY.with(|reg| {
                                    reg.borrow_mut().cdp_registrations.insert(browser_id, registration);
                                });
                            }
                        }
                        let (tx, rx) = mpsc::channel();
                        let id = cdp.lock().unwrap().alloc_id(browser_id, tx);
                        let payload = serde_json::json!({
                            "id": id,
                            "method": method,
                            "params": params,
                        });
                        let bytes = serde_json::to_vec(&payload)?;
                        if host.send_dev_tools_message(Some(&bytes)) == 0 {
                            cdp.lock().unwrap().pending.remove(&(browser_id, id));
                            bail!("CEF rejected send_dev_tools_message for {method}");
                        }
                        Ok(rx)
                    })();
                    let _ = reply.send(res);
                }
                UiAction::ShutdownAll => {
                    let hosts: Vec<BrowserHost> = UI_REGISTRY.with(|reg| {
                        let mut r = reg.borrow_mut();
                        r.shutting_down = true;
                        r.cdp_registrations.clear();
                        let hosts: Vec<BrowserHost> = r
                            .browsers
                            .values()
                            .filter_map(|b| b.host())
                            .collect();
                        if hosts.is_empty() {
                            r.request_contexts.clear();
                        }
                        hosts
                    });
                    if hosts.is_empty() {
                        quit_message_loop();
                    } else {
                        for host in hosts {
                            host.close_browser(1);
                        }
                        let mut guard = ForceQuitTask::new();
                        let _ = post_delayed_task(ThreadId::UI, Some(&mut guard), 5_000);
                    }
                }
            }
        }
    }
}

wrap_task! {
    struct ForceQuitTask;
    impl Task {
        fn execute(&self) {
            UI_REGISTRY.with(|reg| {
                let mut r = reg.borrow_mut();
                r.cdp_registrations.clear();
                r.browsers.clear();
                r.request_contexts.clear();
            });
            quit_message_loop();
        }
    }
}

/// Thread-safe handle used by the background probe orchestrator to talk to the CEF UI thread.
struct UiClient {
    cdp: Arc<Mutex<CdpBroker>>,
    next_view_key: AtomicU64,
}

impl UiClient {
    fn new() -> Self {
        Self {
            cdp: Arc::new(Mutex::new(CdpBroker::default())),
            next_view_key: AtomicU64::new(1),
        }
    }

    fn post(&self, action: UiAction) -> Result<()> {
        let mut task = RunUiAction::new(Arc::new(Mutex::new(Some(action))));
        ensure!(
            post_task(ThreadId::UI, Some(&mut task)) != 0,
            "failed to post task to CEF UI thread"
        );
        Ok(())
    }

    fn create_context(&self, name: &str, cache_path: Option<PathBuf>) -> Result<ContextMeta> {
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::CreateContext {
            name: name.to_owned(),
            cache_path,
            reply: tx,
        })?;
        rx.recv_timeout(Duration::from_secs(10))
            .context("timed out waiting for CreateContext")?
    }

    fn compare_contexts(&self, a: &str, b: &str) -> Result<(bool, bool)> {
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::CompareContexts {
            a: a.to_owned(),
            b: b.to_owned(),
            reply: tx,
        })?;
        rx.recv_timeout(Duration::from_secs(10))
            .context("timed out waiting for CompareContexts")?
    }

    #[allow(clippy::too_many_arguments)]
    fn create_view_and_wait_load(
        &self,
        url: &str,
        width: i32,
        height: i32,
        scale: f32,
        context_name: Option<String>,
        shared_texture: bool,
        frame_rate: i32,
        attach_cdp: bool,
        #[cfg(target_os = "linux")] gpu_producer: Option<GpuFrameProducer>,
        timeout: Duration,
    ) -> Result<(Arc<ViewShared>, i32, u64)> {
        let key = self.next_view_key.fetch_add(1, Ordering::Relaxed) as usize;
        let (load_tx, load_rx) = mpsc::channel();
        let view = ViewShared::new(
            key,
            width,
            height,
            scale,
            load_tx,
            #[cfg(target_os = "linux")]
            gpu_producer,
        );
        let paint_rx = view.arm_next_paint();
        let started = Instant::now();
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::CreateView {
            view: view.clone(),
            url: url.to_owned(),
            context_name,
            shared_texture,
            frame_rate,
            attach_cdp,
            cdp: self.cdp.clone(),
            reply: tx,
        })?;
        let browser_id = rx
            .recv_timeout(timeout)
            .context("timed out creating CEF browser")??;
        let _ = load_rx.recv_timeout(timeout);
        let _ = paint_rx.recv_timeout(Duration::from_secs(4));
        let ready_ms = started.elapsed().as_millis() as u64;
        Ok((view, browser_id, ready_ms))
    }

    fn attach_cdp(&self, browser_id: i32) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::AttachCdp {
            browser_id,
            cdp: self.cdp.clone(),
            reply: tx,
        })?;
        rx.recv_timeout(Duration::from_secs(5))
            .context("timed out attaching CDP observer")?
    }

    fn was_hidden(&self, browser_id: i32, hidden: bool) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::WasHidden {
            browser_id,
            hidden,
            reply: tx,
        })?;
        rx.recv_timeout(Duration::from_secs(5))
            .context("timed out calling was_hidden")?
    }

    fn invalidate(&self, browser_id: i32) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::Invalidate {
            browser_id,
            reply: tx,
        })?;
        rx.recv_timeout(Duration::from_secs(5))
            .context("timed out calling invalidate")?
    }

    fn navigate(&self, browser_id: i32, url: &str) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::Navigate {
            browser_id,
            url: url.to_owned(),
            reply: tx,
        })?;
        rx.recv_timeout(Duration::from_secs(5))
            .context("timed out calling navigate")?
    }

    fn go_back(&self, browser_id: i32) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::GoBack {
            browser_id,
            reply: tx,
        })?;
        rx.recv_timeout(Duration::from_secs(5))
            .context("timed out calling go_back")?
    }

    fn send_cdp(
        &self,
        browser_id: i32,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<CdpReply> {
        let (tx, rx) = mpsc::channel();
        self.post(UiAction::SendCdp {
            browser_id,
            method: method.to_owned(),
            params,
            cdp: self.cdp.clone(),
            reply: tx,
        })?;
        let reply_rx = rx
            .recv_timeout(Duration::from_secs(5))
            .with_context(|| format!("timed out submitting CDP {method}"))??;
        reply_rx
            .recv_timeout(timeout)
            .with_context(|| format!("timed out awaiting CDP reply for {method}"))
    }

    fn eval_json(
        &self,
        browser_id: i32,
        expression: &str,
        timeout: Duration,
    ) -> Result<(serde_json::Value, u64)> {
        let started = Instant::now();
        let reply = self.send_cdp(
            browser_id,
            "Runtime.evaluate",
            serde_json::json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": false,
            }),
            timeout,
        )?;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        ensure!(reply.success, "Runtime.evaluate failed: {}", reply.payload);
        let value = reply
            .payload
            .pointer("/result/value")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        Ok((value, elapsed_ms))
    }

    fn shutdown_all(&self) {
        let _ = self.post(UiAction::ShutdownAll);
    }
}

// ============================================================================
// Telemetry helpers & compact summaries for JSON reports
// ============================================================================

#[derive(Clone, Debug, Serialize)]
struct StageMeasurement {
    label: String,
    tab_count: usize,
    renderer_count: u32,
    renderer_pids: Vec<u32>,
    all_renderers_sandboxed: bool,
    pss_mib: f64,
    pss_anon_mib: f64,
    pss_file_mib: f64,
    pss_shmem_mib: f64,
    private_dirty_mib: f64,
    swap_pss_mib: f64,
    rss_mib: f64,
    drm_resident_mib: f64,
    drm_total_mib: f64,
    cgroup_current_mib: Option<f64>,
    cgroup_peak_mib: Option<f64>,
    cgroup_swap_mib: Option<f64>,
    idle_cpu: Option<CpuUsageSample>,
    snapshot: RamTelemetrySnapshot,
}

fn measure_stage(label: &str, tab_count: usize, cpu_window: Option<Duration>) -> StageMeasurement {
    let pid = std::process::id();
    let snap = ram_telemetry::collect_snapshot(pid, None);
    let idle_cpu = cpu_window.map(|w| ram_telemetry::measure_tree_cpu_blocking(pid, w));
    let renderers: Vec<_> = snap
        .process_tree
        .processes
        .iter()
        .filter(|p| p.role == ProcessRole::Renderer)
        .collect();
    let all_sandboxed =
        !renderers.is_empty() && renderers.iter().all(|p| p.sandbox.is_sandboxed_renderer());
    StageMeasurement {
        label: label.to_owned(),
        tab_count,
        renderer_count: snap.process_tree.renderer_count(),
        renderer_pids: snap.process_tree.renderer_pids(),
        all_renderers_sandboxed: all_sandboxed,
        pss_mib: round2(snap.process_tree.pss_mib()),
        pss_anon_mib: round2(ram_telemetry::kib_to_mib(
            snap.process_tree.totals.pss_anon_kib,
        )),
        pss_file_mib: round2(ram_telemetry::kib_to_mib(
            snap.process_tree.totals.pss_file_kib,
        )),
        pss_shmem_mib: round2(ram_telemetry::kib_to_mib(
            snap.process_tree.totals.pss_shmem_kib,
        )),
        private_dirty_mib: round2(snap.process_tree.private_dirty_mib()),
        swap_pss_mib: round2(snap.process_tree.swap_pss_mib()),
        rss_mib: round2(snap.process_tree.rss_mib()),
        drm_resident_mib: round2(snap.drm_gpu.resident_mib()),
        drm_total_mib: round2(snap.drm_gpu.total_mib()),
        cgroup_current_mib: snap
            .cgroup
            .as_ref()
            .and_then(|c| c.memory_current_bytes)
            .map(|b| round2(ram_telemetry::bytes_to_mib(b))),
        cgroup_peak_mib: snap
            .cgroup
            .as_ref()
            .and_then(|c| c.memory_peak_bytes)
            .map(|b| round2(ram_telemetry::bytes_to_mib(b))),
        cgroup_swap_mib: snap
            .cgroup
            .as_ref()
            .and_then(|c| c.memory_swap_current_bytes)
            .map(|b| round2(ram_telemetry::bytes_to_mib(b))),
        idle_cpu,
        snapshot: snap,
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn emit_json_report<T: Serialize>(report: &T, opts: &ProbeOptions) -> Result<()> {
    let json = serde_json::to_string_pretty(report)?;
    if let Some(path) = &opts.json_out {
        fs::write(path, format!("{json}\n"))
            .with_context(|| format!("failed to write {}", path.display()))?;
    }
    if opts.json_stdout || opts.json_out.is_none() {
        println!("{json}");
    }
    Ok(())
}

// ============================================================================
// Probe B1: Baseline 1-tab, 5-tab, and 20-tab idle footprint
// ============================================================================

#[derive(Serialize)]
struct B1Report {
    probe: &'static str,
    origin_mode: String,
    viewport: [i32; 2],
    scale: f32,
    wayland_display: Option<String>,
    settle_ms: u64,
    cpu_window_ms: u64,
    idle_host_stage: StageMeasurement,
    journal_1tab_stage: Option<StageMeasurement>,
    scaling_stages: Vec<StageMeasurement>,
    marginal_pss_mib_1_to_5: Option<f64>,
    marginal_pss_mib_5_to_20: Option<f64>,
    marginal_pss_mib_1_to_20: Option<f64>,
}

fn run_b1(ui: &UiClient, opts: &ProbeOptions) -> Result<serde_json::Value> {
    let max_tabs = opts.b1_tabs.iter().copied().max().unwrap_or(20).max(1);
    let server = LocalFixtureServer::start(max_tabs.min(20))?;
    let settle = Duration::from_millis(opts.settle_ms);
    let cpu_win = Duration::from_millis(opts.cpu_window_ms);

    // Stage 0: CEF initialized, 0 browsers.
    thread::sleep(Duration::from_millis(800));
    let idle_host_stage = measure_stage("host_0_tabs", 0, Some(cpu_win));

    // Also measure single compiled `omasium://journal/` when running the default ladder.
    let mut opened_views = Vec::new();
    let journal_1tab_stage = if opts.b1_tabs.contains(&1) {
        let (v, bid, _ms) = ui.create_view_and_wait_load(
            "omasium://journal/",
            opts.width,
            opts.height,
            opts.scale,
            None,
            opts.accelerated,
            30,
            false,
            #[cfg(target_os = "linux")]
            None,
            Duration::from_secs(15),
        )?;
        thread::sleep(settle);
        let stage = measure_stage("omasium_journal_1tab", 1, Some(cpu_win));
        // Navigate tab 0 to the HTTP fixture so tab 0 participates cleanly in scaling.
        let url0 = server.url(0, "/tab/0");
        ui.navigate(bid, &url0)?;
        opened_views.push((v, bid));
        thread::sleep(Duration::from_millis(1200));
        Some(stage)
    } else {
        None
    };

    let mut targets = opts.b1_tabs.clone();
    targets.sort_unstable();
    targets.dedup();
    let mut scaling_stages = Vec::new();

    for &target_count in &targets {
        while opened_views.len() < target_count {
            let idx = opened_views.len();
            let origin_idx = match opts.origin_mode.as_str() {
                "same-site" => 0,
                "mixed" => {
                    // 8 same-site + remaining distinct-site (mirroring docs/memory.md B2 spirit)
                    if idx < 8 { 0 } else { idx - 7 }
                }
                _ => idx, // "distinct": every tab on its own loopback origin
            };
            let url = server.url(origin_idx, &format!("/tab/{idx}"));
            let (v, bid, _ms) = ui.create_view_and_wait_load(
                &url,
                opts.width,
                opts.height,
                opts.scale,
                None,
                opts.accelerated,
                30,
                false,
                #[cfg(target_os = "linux")]
                None,
                Duration::from_secs(20),
            )?;
            opened_views.push((v, bid));
        }
        thread::sleep(settle);
        let stage = measure_stage(&format!("tabs_{target_count}"), target_count, Some(cpu_win));
        scaling_stages.push(stage);
    }

    let find_pss = |n: usize| -> Option<f64> {
        scaling_stages
            .iter()
            .find(|s| s.tab_count == n)
            .map(|s| s.pss_mib)
    };
    let marginal_1_to_5 = find_pss(1)
        .zip(find_pss(5))
        .map(|(a, b)| round2((b - a) / 4.0));
    let marginal_5_to_20 = find_pss(5)
        .zip(find_pss(20))
        .map(|(a, b)| round2((b - a) / 15.0));
    let marginal_1_to_20 = find_pss(1)
        .zip(find_pss(20))
        .map(|(a, b)| round2((b - a) / 19.0));

    let report = B1Report {
        probe: "B1",
        origin_mode: opts.origin_mode.clone(),
        viewport: [opts.width, opts.height],
        scale: opts.scale,
        wayland_display: env::var("WAYLAND_DISPLAY").ok(),
        settle_ms: opts.settle_ms,
        cpu_window_ms: opts.cpu_window_ms,
        idle_host_stage,
        journal_1tab_stage,
        scaling_stages,
        marginal_pss_mib_1_to_5: marginal_1_to_5,
        marginal_pss_mib_5_to_20: marginal_5_to_20,
        marginal_pss_mib_1_to_20: marginal_1_to_20,
    };
    Ok(serde_json::to_value(report)?)
}

// ============================================================================
// Probe E1: Lifecycle Probe (Hide + CDP Freeze -> Wait -> Thaw + Reveal)
// ============================================================================

#[derive(Serialize)]
struct E1Report {
    probe: &'static str,
    status: &'static str,
    viewport: [i32; 2],
    settle_ms: u64,
    cdp_freeze_ok: bool,
    cdp_freeze_error: Option<String>,
    cdp_thaw_ok: bool,
    cdp_thaw_reply_ms: u64,
    first_paint_after_wake_ms: Option<u64>,
    js_ready_after_wake_ms: u64,
    dom_sentinel_survived: bool,
    draft_title_survived: bool,
    draft_body_survived: bool,
    draft_title_after: String,
    draft_body_after: String,
    lifecycle_events_observed: Vec<String>,
    target_timer_ticks_before_freeze: u64,
    target_timer_ticks_after_thaw: u64,
    target_timer_ticks_during_frozen_window: u64,
    target_raf_ticks_before_hide: u64,
    target_raf_ticks_after_hide: u64,
    target_paints_while_hidden: u64,
    same_site_sibling_shared_renderer: bool,
    sibling_ticks_before_freeze: u64,
    sibling_ticks_during_target_frozen: u64,
    sibling_progressed_while_target_frozen: bool,
    active_stage: StageMeasurement,
    hidden_stage: StageMeasurement,
    frozen_stage: StageMeasurement,
    thawed_stage: StageMeasurement,
    delta_active_to_hidden: TelemetryDelta,
    delta_hidden_to_frozen: TelemetryDelta,
    delta_active_to_frozen: TelemetryDelta,
    delta_frozen_to_thawed: TelemetryDelta,
}

fn run_e1(ui: &UiClient, opts: &ProbeOptions) -> Result<serde_json::Value> {
    let server = LocalFixtureServer::start(2)?;
    let settle = Duration::from_millis(opts.settle_ms.max(3_000));
    let cpu_win = Duration::from_millis(opts.cpu_window_ms);

    // Open target tab on origin 0 (without CDP attached yet so ProcessPerSite sharing can work!).
    let (target_view, target_bid, _) = ui.create_view_and_wait_load(
        &server.url(0, "/e1-target"),
        opts.width,
        opts.height,
        opts.scale,
        None,
        opts.accelerated,
        60,
        false,
        #[cfg(target_os = "linux")]
        None,
        Duration::from_secs(15),
    )?;
    thread::sleep(Duration::from_millis(800));
    let renderers_after_target =
        ram_telemetry::collect_process_tree(std::process::id()).renderer_pids();

    // Open same-site sibling tab on origin 0 (to verify shared-renderer sibling progress!).
    let (_sibling_view, sibling_bid, _) = ui.create_view_and_wait_load(
        &server.url(0, "/e1-sibling"),
        opts.width,
        opts.height,
        opts.scale,
        None,
        opts.accelerated,
        30,
        false,
        #[cfg(target_os = "linux")]
        None,
        Duration::from_secs(15),
    )?;
    thread::sleep(Duration::from_millis(1_500));
    let renderers_after_sibling =
        ram_telemetry::collect_process_tree(std::process::id()).renderer_pids();
    let same_site_sibling_shared_renderer =
        renderers_after_target.len() == renderers_after_sibling.len();

    // 1. Active baseline (T0)
    let active_stage = measure_stage("e1_active_t0", 2, Some(cpu_win));
    let (pre_hide_state, _) = ui.eval_json(
        target_bid,
        "({timer: window.__timerTicks, raf: window.__rafTicks, vis: document.visibilityState})",
        Duration::from_secs(5),
    )?;
    let raf_before_hide = pre_hide_state["raf"].as_u64().unwrap_or(0);

    // 2. Hide target tab (T2)
    ui.was_hidden(target_bid, true)?;
    thread::sleep(Duration::from_millis(300));
    let paints_at_hide = target_view.total_paints();
    thread::sleep(Duration::from_millis(2_000));
    let paints_after_hide_wait = target_view.total_paints();
    let target_paints_while_hidden = paints_after_hide_wait.saturating_sub(paints_at_hide);
    let hidden_stage = measure_stage("e1_hidden_t2", 2, Some(cpu_win));

    let (post_hide_state, _) = ui.eval_json(
        target_bid,
        "({timer: window.__timerTicks, raf: window.__rafTicks, vis: document.visibilityState})",
        Duration::from_secs(5),
    )?;
    let raf_after_hide = post_hide_state["raf"].as_u64().unwrap_or(0);
    let timer_before_freeze = post_hide_state["timer"].as_u64().unwrap_or(0);

    let (sib_before_val, _) =
        ui.eval_json(sibling_bid, "window.__siblingTicks", Duration::from_secs(5))?;
    let sibling_ticks_before_freeze = sib_before_val.as_u64().unwrap_or(0);

    // 3. Freeze target tab via CDP Page.setWebLifecycleState("frozen") (T3)
    let freeze_reply = ui.send_cdp(
        target_bid,
        "Page.setWebLifecycleState",
        serde_json::json!({ "state": "frozen" }),
        Duration::from_secs(10),
    )?;
    let cdp_freeze_ok = freeze_reply.success;
    let cdp_freeze_error = (!cdp_freeze_ok).then(|| freeze_reply.payload.to_string());

    // Wait settle window while target is frozen (do NOT evaluate JS on frozen target!).
    thread::sleep(settle);
    let frozen_stage = measure_stage("e1_frozen_t3", 2, Some(cpu_win));

    // Check whether the same-site sibling continued progressing while target was frozen!
    let (sib_during_val, _) =
        ui.eval_json(sibling_bid, "window.__siblingTicks", Duration::from_secs(5))?;
    let sibling_ticks_during = sib_during_val.as_u64().unwrap_or(0);
    let sibling_delta = sibling_ticks_during.saturating_sub(sibling_ticks_before_freeze);

    // 4. Thaw while hidden -> Reveal -> Measure wake latency & verify DOM/form intact
    let paint_rx = target_view.arm_next_paint();
    let wake_start = Instant::now();
    let thaw_reply = ui.send_cdp(
        target_bid,
        "Page.setWebLifecycleState",
        serde_json::json!({ "state": "active" }),
        Duration::from_secs(10),
    )?;
    let cdp_thaw_reply_ms = thaw_reply
        .received_at
        .saturating_duration_since(wake_start)
        .as_millis() as u64;
    let cdp_thaw_ok = thaw_reply.success;

    ui.was_hidden(target_bid, false)?;
    ui.invalidate(target_bid)?;

    let first_paint_after_wake_ms = paint_rx
        .recv_timeout(Duration::from_secs(5))
        .ok()
        .map(|ts| ts.saturating_duration_since(wake_start).as_millis() as u64);

    let (post_wake_state, _) = ui.eval_json(
        target_bid,
        "({
            sentinel: window.__omasiumSentinel ? window.__omasiumSentinel.token : null,
            title: document.getElementById('draft-title').value,
            body: document.getElementById('draft-body').value,
            events: window.__events,
            timer: window.__timerTicks,
            vis: document.visibilityState,
            payloadByte: window.__payload ? window.__payload[4096] : -1
        })",
        Duration::from_secs(5),
    )?;
    let js_ready_after_wake_ms = wake_start.elapsed().as_millis() as u64;

    thread::sleep(Duration::from_millis(1_000));
    let thawed_stage = measure_stage("e1_thawed_t0", 2, Some(cpu_win));

    let sentinel_ok = post_wake_state["sentinel"].as_str() == Some("alive-e1-42")
        && post_wake_state["payloadByte"].as_i64() == Some(1);
    let draft_title_after = post_wake_state["title"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let draft_body_after = post_wake_state["body"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let draft_title_survived = draft_title_after == "Omasium E1 Draft Title — 16KiB Asahi";
    let draft_body_survived =
        draft_body_after == "Unsaved draft paragraph 1.\nPreserved across T2 hide + T3 CDP freeze.";
    let lifecycle_events_observed: Vec<String> = post_wake_state["events"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let timer_after_thaw = post_wake_state["timer"].as_u64().unwrap_or(0);
    let timer_during_frozen = timer_after_thaw.saturating_sub(timer_before_freeze);

    let pass = cdp_freeze_ok
        && cdp_thaw_ok
        && sentinel_ok
        && draft_title_survived
        && draft_body_survived
        && first_paint_after_wake_ms.is_some()
        && sibling_delta > 0
        && lifecycle_events_observed.iter().any(|e| e == "freeze")
        && lifecycle_events_observed.iter().any(|e| e == "resume");

    let report = E1Report {
        probe: "E1",
        status: if pass { "pass" } else { "fail" },
        viewport: [opts.width, opts.height],
        settle_ms: settle.as_millis() as u64,
        cdp_freeze_ok,
        cdp_freeze_error,
        cdp_thaw_ok,
        cdp_thaw_reply_ms,
        first_paint_after_wake_ms,
        js_ready_after_wake_ms,
        dom_sentinel_survived: sentinel_ok,
        draft_title_survived,
        draft_body_survived,
        draft_title_after,
        draft_body_after,
        lifecycle_events_observed,
        target_timer_ticks_before_freeze: timer_before_freeze,
        target_timer_ticks_after_thaw: timer_after_thaw,
        target_timer_ticks_during_frozen_window: timer_during_frozen,
        target_raf_ticks_before_hide: raf_before_hide,
        target_raf_ticks_after_hide: raf_after_hide,
        target_paints_while_hidden,
        same_site_sibling_shared_renderer,
        sibling_ticks_before_freeze,
        sibling_ticks_during_target_frozen: sibling_delta,
        sibling_progressed_while_target_frozen: sibling_delta > 0,
        delta_active_to_hidden: TelemetryDelta::between(
            &active_stage.snapshot,
            &hidden_stage.snapshot,
        ),
        delta_hidden_to_frozen: TelemetryDelta::between(
            &hidden_stage.snapshot,
            &frozen_stage.snapshot,
        ),
        delta_active_to_frozen: TelemetryDelta::between(
            &active_stage.snapshot,
            &frozen_stage.snapshot,
        ),
        delta_frozen_to_thawed: TelemetryDelta::between(
            &frozen_stage.snapshot,
            &thawed_stage.snapshot,
        ),
        active_stage,
        hidden_stage,
        frozen_stage,
        thawed_stage,
    };
    Ok(serde_json::to_value(report)?)
}

// ============================================================================
// Probe E2: Chromium Memory Pressure Behavior
// ============================================================================

#[derive(Serialize)]
struct PerPidPssDelta {
    pid: u32,
    role: ProcessRole,
    before_pss_mib: f64,
    after_pss_mib: f64,
    delta_pss_mib: f64,
}

#[derive(Serialize)]
struct PressureStepResult {
    level: String,
    cdp_ok: bool,
    cdp_error: Option<String>,
    cdp_reply_ms: u64,
    snapshot_after_500ms: StageMeasurement,
    snapshot_after_2s: StageMeasurement,
    snapshot_after_5s: StageMeasurement,
    delta_to_2s: TelemetryDelta,
    delta_to_5s: TelemetryDelta,
    per_process_pss_deltas_to_5s: Vec<PerPidPssDelta>,
    all_tab_sentinels_intact: bool,
    post_pressure_eval_latencies_ms: Vec<u64>,
}

#[derive(Serialize)]
struct E2Report {
    probe: &'static str,
    status: &'static str,
    tab_count: usize,
    baseline_no_injection_start: StageMeasurement,
    baseline_no_injection_after_3s: StageMeasurement,
    baseline_drift_delta: TelemetryDelta,
    moderate_step: PressureStepResult,
    critical_step: PressureStepResult,
}

fn per_pid_deltas(
    before: &RamTelemetrySnapshot,
    after: &RamTelemetrySnapshot,
) -> Vec<PerPidPssDelta> {
    let before_map: HashMap<u32, (ProcessRole, u64)> = before
        .process_tree
        .processes
        .iter()
        .map(|p| (p.pid, (p.role, p.smaps.pss_kib)))
        .collect();
    let mut out = Vec::new();
    for p in &after.process_tree.processes {
        let b_kib = before_map.get(&p.pid).map_or(0, |x| x.1);
        let b_mib = round2(ram_telemetry::kib_to_mib(b_kib));
        let a_mib = round2(ram_telemetry::kib_to_mib(p.smaps.pss_kib));
        out.push(PerPidPssDelta {
            pid: p.pid,
            role: p.role,
            before_pss_mib: b_mib,
            after_pss_mib: a_mib,
            delta_pss_mib: round2(a_mib - b_mib),
        });
    }
    out
}

fn run_e2(ui: &UiClient, opts: &ProbeOptions) -> Result<serde_json::Value> {
    let server = LocalFixtureServer::start(4)?;
    let mut tabs = Vec::new();
    for i in 0..4 {
        // Seed one history navigation first so BFCache can hold a previous document.
        let prev_url = server.url(i, &format!("/e2-bfcache-prev/{i}"));
        let (view, bid, _) = ui.create_view_and_wait_load(
            &prev_url,
            opts.width,
            opts.height,
            opts.scale,
            None,
            opts.accelerated,
            30,
            true,
            #[cfg(target_os = "linux")]
            None,
            Duration::from_secs(15),
        )?;
        thread::sleep(Duration::from_millis(350));
        let heavy_url = server.url(i, &format!("/e2-heavy/{i}"));
        ui.navigate(bid, &heavy_url)?;
        tabs.push((view, bid, i));
    }
    thread::sleep(Duration::from_millis(opts.settle_ms.max(2_500)));

    // Confirm all 4 tabs loaded their heavy page before sampling baseline.
    for &(_, bid, i) in &tabs {
        let _ = ui.eval_json(
            bid,
            &format!("window.__e2Sentinel === 'e2-intact-{i}'"),
            Duration::from_secs(5),
        );
    }

    // 1. Baseline observation with ZERO synthetic injection.
    let baseline_start = measure_stage("e2_baseline_t0", tabs.len(), None);
    thread::sleep(Duration::from_secs(3));
    let baseline_3s = measure_stage("e2_baseline_t3s", tabs.len(), None);
    let baseline_drift_delta =
        TelemetryDelta::between(&baseline_start.snapshot, &baseline_3s.snapshot);

    // Helper to issue ONE Memory.simulatePressureNotification on tab 0 (never loop over targets).
    let run_level = |level: &str, reference: &StageMeasurement| -> Result<PressureStepResult> {
        let t0 = Instant::now();
        let reply = ui.send_cdp(
            tabs[0].1,
            "Memory.simulatePressureNotification",
            serde_json::json!({ "level": level }),
            Duration::from_secs(10),
        )?;
        let cdp_reply_ms = t0.elapsed().as_millis() as u64;
        let cdp_ok = reply.success;
        let cdp_error = (!cdp_ok).then(|| reply.payload.to_string());

        thread::sleep(Duration::from_millis(500));
        let s_500ms = measure_stage(&format!("e2_{level}_500ms"), tabs.len(), None);
        thread::sleep(Duration::from_millis(1_500));
        let s_2s = measure_stage(&format!("e2_{level}_2s"), tabs.len(), None);
        thread::sleep(Duration::from_millis(3_000));
        let s_5s = measure_stage(&format!("e2_{level}_5s"), tabs.len(), None);

        let mut all_intact = true;
        let mut latencies = Vec::new();
        for &(_, bid, i) in &tabs {
            match ui.eval_json(
                bid,
                &format!(
                    "(window.__e2Sentinel === 'e2-intact-{i}') && (document.getElementById('e2-input').value === 'survives-pressure-{i}')"
                ),
                Duration::from_secs(5),
            ) {
                Ok((val, ms)) => {
                    latencies.push(ms);
                    if val.as_bool() != Some(true) {
                        all_intact = false;
                    }
                }
                Err(_) => {
                    all_intact = false;
                }
            }
        }

        Ok(PressureStepResult {
            level: level.to_owned(),
            cdp_ok,
            cdp_error,
            cdp_reply_ms,
            delta_to_2s: TelemetryDelta::between(&reference.snapshot, &s_2s.snapshot),
            delta_to_5s: TelemetryDelta::between(&reference.snapshot, &s_5s.snapshot),
            per_process_pss_deltas_to_5s: per_pid_deltas(&reference.snapshot, &s_5s.snapshot),
            snapshot_after_500ms: s_500ms,
            snapshot_after_2s: s_2s,
            snapshot_after_5s: s_5s,
            all_tab_sentinels_intact: all_intact,
            post_pressure_eval_latencies_ms: latencies,
        })
    };

    let moderate_step = run_level("moderate", &baseline_3s)?;
    let critical_step = run_level("critical", &moderate_step.snapshot_after_5s)?;

    // Also test a quick GoBack on tab 0 to see if BFCache survived or reloaded (non-fatal).
    let _ = ui.go_back(tabs[0].1);

    let pass = moderate_step.cdp_ok
        && critical_step.cdp_ok
        && moderate_step.all_tab_sentinels_intact
        && critical_step.all_tab_sentinels_intact;

    let report = E2Report {
        probe: "E2",
        status: if pass { "pass" } else { "fail" },
        tab_count: tabs.len(),
        baseline_no_injection_start: baseline_start,
        baseline_no_injection_after_3s: baseline_3s,
        baseline_drift_delta,
        moderate_step,
        critical_step,
    };
    Ok(serde_json::to_value(report)?)
}

// ============================================================================
// Probe E3: Multi-profile CefRequestContext & Process Model (Same-Site / Cross-Site)
// ============================================================================

#[derive(Serialize)]
struct ProfileIsolationResult {
    profile_a: ContextMeta,
    profile_b: ContextMeta,
    private_ctx: ContextMeta,
    a_same_as_b: bool,
    a_sharing_with_b: bool,
    a_sharing_with_private: bool,
    b_sharing_with_private: bool,
    local_storage_isolated: bool,
    cookies_isolated: bool,
    observed_values: BTreeMap<String, serde_json::Value>,
    renderers_after_profile_a: Vec<u32>,
    renderers_after_profile_b: Vec<u32>,
    renderers_after_private: Vec<u32>,
    distinct_renderers_per_context: bool,
}

#[derive(Serialize)]
struct E3Report {
    probe: &'static str,
    status: &'static str,
    variant: String,
    attach_cdp_before: bool,
    profile_isolation: ProfileIsolationResult,
    stage_3_profiles: StageMeasurement,
    stage_10_same_site_before_cdp: StageMeasurement,
    stage_10_same_site_after_cdp: StageMeasurement,
    stage_plus_4_cross_site: StageMeasurement,
    extra_renderers_for_10_same_site: i64,
    extra_renderers_for_4_cross_site: i64,
    all_renderers_sandboxed: bool,
}

fn run_e3(ui: &UiClient, opts: &ProbeOptions, root_cache_path: &Path) -> Result<serde_json::Value> {
    let server = LocalFixtureServer::start(6)?;
    let settle = Duration::from_millis(opts.settle_ms);

    // 1. Create two distinct persistent profiles under root_cache_path + one private ephemeral context.
    let profile_a = ui.create_context("profile-a", Some(root_cache_path.join("profile-a")))?;
    let profile_b = ui.create_context("profile-b", Some(root_cache_path.join("profile-b")))?;
    let private_ctx = ui.create_context("private", None)?;

    let (a_same_as_b, a_sharing_with_b) = ui.compare_contexts("profile-a", "profile-b")?;
    let (_, a_sharing_with_private) = ui.compare_contexts("profile-a", "private")?;
    let (_, b_sharing_with_private) = ui.compare_contexts("profile-b", "private")?;

    let same_host = opts.use_localhost.then_some("localhost");
    let shared_origin_url = server.url_with_host(0, same_host, "/e3-profile");

    let (_va, bid_a, _) = ui.create_view_and_wait_load(
        &shared_origin_url,
        opts.width,
        opts.height,
        opts.scale,
        Some("profile-a".into()),
        opts.accelerated,
        30,
        true,
        #[cfg(target_os = "linux")]
        None,
        Duration::from_secs(15),
    )?;
    thread::sleep(Duration::from_millis(600));
    let renderers_after_profile_a =
        ram_telemetry::collect_process_tree(std::process::id()).renderer_pids();

    let (_vb, bid_b, _) = ui.create_view_and_wait_load(
        &shared_origin_url,
        opts.width,
        opts.height,
        opts.scale,
        Some("profile-b".into()),
        opts.accelerated,
        30,
        true,
        #[cfg(target_os = "linux")]
        None,
        Duration::from_secs(15),
    )?;
    thread::sleep(Duration::from_millis(600));
    let renderers_after_profile_b =
        ram_telemetry::collect_process_tree(std::process::id()).renderer_pids();

    let (_vp, bid_p, _) = ui.create_view_and_wait_load(
        &shared_origin_url,
        opts.width,
        opts.height,
        opts.scale,
        Some("private".into()),
        opts.accelerated,
        30,
        true,
        #[cfg(target_os = "linux")]
        None,
        Duration::from_secs(15),
    )?;
    thread::sleep(Duration::from_millis(600));
    let renderers_after_private =
        ram_telemetry::collect_process_tree(std::process::id()).renderer_pids();

    // Write unique localStorage + cookie values into each context on the SAME origin, then read back.
    for (bid, tag) in [(bid_a, "alpha"), (bid_b, "beta"), (bid_p, "ephemeral")] {
        let _ = ui.eval_json(
            bid,
            &format!(
                "localStorage.setItem('omasium_profile', '{tag}'); document.cookie = 'omasium_who={tag}; path=/'; true"
            ),
            Duration::from_secs(5),
        )?;
    }

    let mut observed_values = BTreeMap::new();
    for (name, bid) in [
        ("profile-a", bid_a),
        ("profile-b", bid_b),
        ("private", bid_p),
    ] {
        let (val, _) = ui.eval_json(
            bid,
            "({ls: localStorage.getItem('omasium_profile'), cookie: document.cookie})",
            Duration::from_secs(5),
        )?;
        observed_values.insert(name.to_owned(), val);
    }

    let local_storage_isolated = observed_values["profile-a"]["ls"].as_str() == Some("alpha")
        && observed_values["profile-b"]["ls"].as_str() == Some("beta")
        && observed_values["private"]["ls"].as_str() == Some("ephemeral");
    let cookies_isolated = observed_values["profile-a"]["cookie"]
        .as_str()
        .is_some_and(|s| {
            s.contains("omasium_who=alpha") && !s.contains("beta") && !s.contains("ephemeral")
        })
        && observed_values["profile-b"]["cookie"]
            .as_str()
            .is_some_and(|s| {
                s.contains("omasium_who=beta") && !s.contains("alpha") && !s.contains("ephemeral")
            })
        && observed_values["private"]["cookie"]
            .as_str()
            .is_some_and(|s| {
                s.contains("omasium_who=ephemeral") && !s.contains("alpha") && !s.contains("beta")
            });

    let distinct_renderers_per_context = renderers_after_profile_b.len()
        > renderers_after_profile_a.len()
        && renderers_after_private.len() > renderers_after_profile_b.len();

    let stage_3_profiles = measure_stage("e3_3_profiles", 3, None);

    // 2. Open 10 same-site pages inside `profile-a` on origin 0 (testing renderer packing).
    let mut same_site_bids = Vec::new();
    for i in 0..10 {
        let url = server.url_with_host(0, same_host, &format!("/same/{i}"));
        let (_v, bid, _) = ui.create_view_and_wait_load(
            &url,
            opts.width,
            opts.height,
            opts.scale,
            Some("profile-a".into()),
            opts.accelerated,
            30,
            opts.attach_cdp_before,
            #[cfg(target_os = "linux")]
            None,
            Duration::from_secs(15),
        )?;
        same_site_bids.push(bid);
    }
    thread::sleep(settle);
    let stage_10_same_site_before_cdp = measure_stage("e3_10_same_site_before_cdp", 13, None);

    // Attach CDP observers to the 10 same-site tabs afterward to see if CDP changes process count.
    for &bid in &same_site_bids {
        ui.attach_cdp(bid)?;
    }
    thread::sleep(Duration::from_millis(800));
    let stage_10_same_site_after_cdp = measure_stage("e3_10_same_site_after_cdp", 13, None);

    // 3. Open 4 cross-site pages inside `profile-a` on distinct origins 1..=4 (Site Isolation check).
    for i in 0..4 {
        let url = server.url(i + 1, &format!("/cross/{i}"));
        let _ = ui.create_view_and_wait_load(
            &url,
            opts.width,
            opts.height,
            opts.scale,
            Some("profile-a".into()),
            opts.accelerated,
            30,
            false,
            #[cfg(target_os = "linux")]
            None,
            Duration::from_secs(15),
        )?;
    }
    thread::sleep(settle);
    let stage_plus_4_cross_site = measure_stage("e3_plus_4_cross_site", 17, None);

    let extra_same = stage_10_same_site_before_cdp.renderer_count as i64
        - stage_3_profiles.renderer_count as i64;
    let extra_cross = stage_plus_4_cross_site.renderer_count as i64
        - stage_10_same_site_after_cdp.renderer_count as i64;
    let all_sandboxed = stage_plus_4_cross_site.all_renderers_sandboxed;

    let pass = !a_same_as_b
        && !a_sharing_with_b
        && !a_sharing_with_private
        && !b_sharing_with_private
        && local_storage_isolated
        && cookies_isolated
        && distinct_renderers_per_context
        && extra_cross >= 4
        && all_sandboxed;

    let report = E3Report {
        probe: "E3",
        status: if pass { "pass" } else { "fail" },
        variant: opts.variant.clone(),
        attach_cdp_before: opts.attach_cdp_before,
        profile_isolation: ProfileIsolationResult {
            profile_a,
            profile_b,
            private_ctx,
            a_same_as_b,
            a_sharing_with_b,
            a_sharing_with_private,
            b_sharing_with_private,
            local_storage_isolated,
            cookies_isolated,
            observed_values,
            renderers_after_profile_a,
            renderers_after_profile_b,
            renderers_after_private,
            distinct_renderers_per_context,
        },
        stage_3_profiles,
        stage_10_same_site_before_cdp,
        stage_10_same_site_after_cdp,
        stage_plus_4_cross_site,
        extra_renderers_for_10_same_site: extra_same,
        extra_renderers_for_4_cross_site: extra_cross,
        all_renderers_sandboxed: all_sandboxed,
    };
    Ok(serde_json::to_value(report)?)
}

// ============================================================================
// Probe E4: Hidden Surface Retirement & DRM/RSS Delta (5 views -> hide 4)
// ============================================================================

#[derive(Serialize)]
struct E4ViewStats {
    view_index: usize,
    hidden: bool,
    paints_at_5_visible: u64,
    paints_at_hide_t2s: u64,
    paints_at_hide_t10s: u64,
    paints_during_2s_to_10s: u64,
    gpu_copies_total: u64,
    gpu_copy_errors: u64,
    retired_pool_slots: usize,
    retired_pool_bytes: u64,
}

#[derive(Serialize)]
struct E4Report {
    probe: &'static str,
    status: &'static str,
    render_mode: String,
    vulkan_init_note: Option<String>,
    viewport: [i32; 2],
    scale: f32,
    owned_pool_bytes_5_visible: u64,
    owned_pool_bytes_after_retire: u64,
    open_fds_5_visible: Option<usize>,
    open_fds_after_retire: Option<usize>,
    hidden_views_stopped_painting: bool,
    visible_view_kept_painting: bool,
    reveal_view1_paint_ms: Option<u64>,
    stage_all_5_visible: StageMeasurement,
    stage_after_was_hidden_only: StageMeasurement,
    stage_after_pool_retire_immediate: StageMeasurement,
    stage_after_2s: StageMeasurement,
    stage_after_10s: StageMeasurement,
    stage_after_long_settle: Option<StageMeasurement>,
    delta_5vis_to_was_hidden_only: TelemetryDelta,
    delta_was_hidden_to_pool_retire: TelemetryDelta,
    delta_5vis_to_10s: TelemetryDelta,
    views: Vec<E4ViewStats>,
}

fn run_e4(ui: &UiClient, opts: &ProbeOptions) -> Result<serde_json::Value> {
    let server = LocalFixtureServer::start(5)?;

    #[cfg(target_os = "linux")]
    let (use_accel, vulkan_note) = if opts.accelerated {
        match GpuFrameProducer::new(DEFAULT_POOL_SLOTS) {
            Ok(probe_prod) => {
                drop(probe_prod);
                (true, None)
            }
            Err(err) => (false, Some(format!("GpuFrameProducer unavailable: {err}"))),
        }
    } else {
        (
            false,
            Some("software OSR mode (--accelerated not set)".into()),
        )
    };
    #[cfg(not(target_os = "linux"))]
    let (use_accel, vulkan_note) = (false, Some("non-linux".into()));

    let mut views = Vec::new();
    for i in 0..5 {
        #[cfg(target_os = "linux")]
        let prod = if use_accel {
            Some(GpuFrameProducer::new(DEFAULT_POOL_SLOTS)?)
        } else {
            None
        };
        let url = server.url(i, &format!("/e4-animated/{i}"));
        let (view, bid, _) = ui.create_view_and_wait_load(
            &url,
            opts.width,
            opts.height,
            opts.scale,
            None,
            use_accel,
            60,
            false,
            #[cfg(target_os = "linux")]
            prod,
            Duration::from_secs(20),
        )?;
        views.push((view, bid));
    }

    // Let all 5 views actively animate and populate their 3-slot pools.
    thread::sleep(Duration::from_millis(opts.settle_ms.max(2_500)));

    let paints_5_vis: Vec<u64> = views.iter().map(|(v, _)| v.total_paints()).collect();
    let owned_pool_bytes_5_visible: u64 = views
        .iter()
        .map(|(v, _)| {
            v.last_allocation_bytes
                .load(Ordering::Relaxed)
                .saturating_mul(DEFAULT_POOL_SLOTS as u64)
        })
        .sum();
    #[cfg(target_os = "linux")]
    let open_fds_5_visible = open_fd_count().ok();
    #[cfg(not(target_os = "linux"))]
    let open_fds_5_visible: Option<usize> = None;

    let stage_all_5_visible = measure_stage("e4_all_5_visible", 5, None);

    // Step 2a: Call WasHidden(true) on views 1..=4 WITHOUT retiring Omasium's pools yet
    // so we separate CEF's own hide behavior from Omasium's slot-pool retirement!
    for &(_, bid) in &views[1..] {
        ui.was_hidden(bid, true)?;
    }
    thread::sleep(Duration::from_millis(500));
    let stage_after_was_hidden_only = measure_stage("e4_after_was_hidden_only", 5, None);

    // Step 2b: Retire Omasium's owned GPU slot pools for hidden views 1..=4.
    let mut retired_meta = [(0usize, 0u64); 5];
    #[cfg(target_os = "linux")]
    for (idx, (v, _)) in views.iter().enumerate().skip(1) {
        retired_meta[idx] = v.retire_gpu_pool();
    }
    let owned_pool_bytes_after_retire: u64 = views
        .iter()
        .map(|(v, _)| {
            v.last_allocation_bytes
                .load(Ordering::Relaxed)
                .saturating_mul(DEFAULT_POOL_SLOTS as u64)
        })
        .sum();
    #[cfg(target_os = "linux")]
    let open_fds_after_retire = open_fd_count().ok();
    #[cfg(not(target_os = "linux"))]
    let open_fds_after_retire: Option<usize> = None;

    thread::sleep(Duration::from_millis(500));
    let stage_after_pool_retire_immediate =
        measure_stage("e4_after_pool_retire_immediate", 5, None);

    // Step 2c: Settle 2s and 10s, tracking whether hidden views stopped painting while view 0 continues.
    thread::sleep(Duration::from_millis(1_500));
    let paints_at_2s: Vec<u64> = views.iter().map(|(v, _)| v.total_paints()).collect();
    let stage_after_2s = measure_stage("e4_after_2s", 5, None);

    thread::sleep(Duration::from_secs(8));
    let paints_at_10s: Vec<u64> = views.iter().map(|(v, _)| v.total_paints()).collect();
    let stage_after_10s = measure_stage("e4_after_10s", 5, None);

    let stage_after_long_settle = if let Some(long_ms) = opts.long_settle_ms {
        if long_ms > 10_000 {
            thread::sleep(Duration::from_millis(long_ms - 10_000));
            Some(measure_stage(
                &format!("e4_after_{}s", long_ms / 1000),
                5,
                None,
            ))
        } else {
            None
        }
    } else {
        None
    };

    // Step 3: Reveal view 1 and verify fresh frame arrives.
    #[cfg(target_os = "linux")]
    if use_accel {
        views[1].0.reinstall_gpu_pool()?;
    }
    let reveal_rx = views[1].0.arm_next_paint();
    let reveal_start = Instant::now();
    ui.was_hidden(views[1].1, false)?;
    ui.invalidate(views[1].1)?;
    let reveal_view1_paint_ms = reveal_rx
        .recv_timeout(Duration::from_secs(5))
        .ok()
        .map(|ts| ts.saturating_duration_since(reveal_start).as_millis() as u64);

    let mut view_stats = Vec::with_capacity(5);
    for i in 0..5 {
        let delta_2_to_10 = paints_at_10s[i].saturating_sub(paints_at_2s[i]);
        view_stats.push(E4ViewStats {
            view_index: i,
            hidden: i > 0,
            paints_at_5_visible: paints_5_vis[i],
            paints_at_hide_t2s: paints_at_2s[i],
            paints_at_hide_t10s: paints_at_10s[i],
            paints_during_2s_to_10s: delta_2_to_10,
            gpu_copies_total: views[i].0.gpu_copies.load(Ordering::Relaxed),
            gpu_copy_errors: views[i].0.gpu_copy_errors.load(Ordering::Relaxed),
            retired_pool_slots: retired_meta[i].0,
            retired_pool_bytes: retired_meta[i].1,
        });
    }

    let hidden_views_stopped_painting = view_stats[1..]
        .iter()
        .all(|v| v.paints_during_2s_to_10s == 0);
    let visible_view_kept_painting = view_stats[0].paints_during_2s_to_10s > 0;
    let total_gpu_errors: u64 = view_stats.iter().map(|v| v.gpu_copy_errors).sum();
    let any_accel_paints = views
        .iter()
        .any(|(v, _)| v.accelerated_paints.load(Ordering::Relaxed) > 0);
    let render_mode = if use_accel && any_accel_paints {
        "accelerated_dmabuf".to_owned()
    } else if use_accel {
        "accelerated_requested_software_observed".to_owned()
    } else {
        "software_osr".to_owned()
    };

    let pass = hidden_views_stopped_painting
        && visible_view_kept_painting
        && reveal_view1_paint_ms.is_some()
        && total_gpu_errors == 0
        && (!use_accel
            || (any_accel_paints && owned_pool_bytes_5_visible > owned_pool_bytes_after_retire));

    let report = E4Report {
        probe: "E4",
        status: if pass { "pass" } else { "fail" },
        render_mode,
        vulkan_init_note: vulkan_note,
        viewport: [opts.width, opts.height],
        scale: opts.scale,
        owned_pool_bytes_5_visible,
        owned_pool_bytes_after_retire,
        open_fds_5_visible,
        open_fds_after_retire,
        hidden_views_stopped_painting,
        visible_view_kept_painting,
        reveal_view1_paint_ms,
        delta_5vis_to_was_hidden_only: TelemetryDelta::between(
            &stage_all_5_visible.snapshot,
            &stage_after_was_hidden_only.snapshot,
        ),
        delta_was_hidden_to_pool_retire: TelemetryDelta::between(
            &stage_after_was_hidden_only.snapshot,
            &stage_after_pool_retire_immediate.snapshot,
        ),
        delta_5vis_to_10s: TelemetryDelta::between(
            &stage_all_5_visible.snapshot,
            &stage_after_10s.snapshot,
        ),
        stage_all_5_visible,
        stage_after_was_hidden_only,
        stage_after_pool_retire_immediate,
        stage_after_2s,
        stage_after_10s,
        stage_after_long_settle,
        views: view_stats,
    };
    Ok(serde_json::to_value(report)?)
}

// ============================================================================
// Probe E5: External Worker Floor & `systemd-run --user --scope` Cgroup v2
// ============================================================================

#[derive(Serialize)]
struct E5WorkerReport {
    probe: &'static str,
    label: String,
    status: &'static str,
    pid: u32,
    wayland_display: Option<String>,
    first_ready_ms: u64,
    active_stage: StageMeasurement,
    hidden_stage: Option<StageMeasurement>,
    delta_active_to_hidden: Option<TelemetryDelta>,
}

fn run_e5_worker(ui: &UiClient, opts: &ProbeOptions) -> Result<serde_json::Value> {
    let server = LocalFixtureServer::start(1)?;
    let settle = Duration::from_millis(opts.settle_ms);
    let cpu_win = Duration::from_millis(opts.cpu_window_ms);

    let (_view, bid, first_ready_ms) = ui.create_view_and_wait_load(
        &server.url(0, "/worker"),
        opts.width,
        opts.height,
        opts.scale,
        None,
        opts.accelerated,
        30,
        true,
        #[cfg(target_os = "linux")]
        None,
        Duration::from_secs(20),
    )?;
    let (ready_val, _) =
        ui.eval_json(bid, "window.__workerReady === true", Duration::from_secs(5))?;
    ensure!(
        ready_val.as_bool() == Some(true),
        "worker page JS not ready"
    );

    thread::sleep(settle);
    let active_stage = measure_stage(
        &format!("e5_worker_{}_active", opts.worker_label),
        1,
        Some(cpu_win),
    );

    let (hidden_stage, delta_active_to_hidden) = if let Some(hide_ms) = opts.hide_after_ms {
        ui.was_hidden(bid, true)?;
        thread::sleep(Duration::from_millis(hide_ms));
        let hs = measure_stage(
            &format!("e5_worker_{}_hidden", opts.worker_label),
            1,
            Some(cpu_win),
        );
        let delta = TelemetryDelta::between(&active_stage.snapshot, &hs.snapshot);
        (Some(hs), Some(delta))
    } else {
        (None, None)
    };

    let pass = active_stage.all_renderers_sandboxed && active_stage.pss_mib > 0.0;
    let report = E5WorkerReport {
        probe: "E5-worker",
        label: opts.worker_label.clone(),
        status: if pass { "pass" } else { "fail" },
        pid: std::process::id(),
        wayland_display: env::var("WAYLAND_DISPLAY").ok(),
        first_ready_ms,
        active_stage,
        hidden_stage,
        delta_active_to_hidden,
    };
    Ok(serde_json::to_value(report)?)
}

#[derive(Serialize)]
struct E5RunEntry {
    label: String,
    confined_with_systemd_scope: bool,
    scope_unit: Option<String>,
    flags: Vec<String>,
    wall_ms: u64,
    exit_code: Option<i32>,
    worker_report: Option<serde_json::Value>,
    error: Option<String>,
}

#[derive(Serialize)]
struct E5CoordinatorReport {
    probe: &'static str,
    status: &'static str,
    note_shared_libcef_coordinator: &'static str,
    systemd_run_available: bool,
    runs: Vec<E5RunEntry>,
}

/// Pre-init E5 coordinator: runs BEFORE `cef::initialize()` so the parent does
/// not start a CEF process tree while spawning fresh isolated worker processes.
pub fn run_e5_coordinator() -> Result<()> {
    let opts = ProbeOptions::from_env()?;
    let exe = env::current_exe().context("cannot determine omasium-cef path")?;

    let systemd_run_available = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--", "/bin/true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    let has_wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());

    let mut runs = Vec::new();

    // 1. Direct isolated worker (default Wayland OSR if available, else headless)
    let default_flags = if has_wayland {
        vec![
            "--ozone-platform=wayland".into(),
            "--disable-features=WaylandFractionalScaleV1".into(),
        ]
    } else {
        vec!["--ozone-platform=headless".into(), "--disable-gpu".into()]
    };
    runs.push(spawn_e5_worker(
        &exe,
        "direct_default_fresh",
        false,
        true,
        &default_flags,
        has_wayland,
        &opts,
    ));

    // 2. Direct isolated worker repeat (warm file cache)
    runs.push(spawn_e5_worker(
        &exe,
        "direct_default_warm",
        false,
        true,
        &default_flags,
        has_wayland,
        &opts,
    ));

    // 3. Headless software worker (`--ozone-platform=headless --disable-gpu`)
    let headless_flags = vec!["--ozone-platform=headless".into(), "--disable-gpu".into()];
    runs.push(spawn_e5_worker(
        &exe,
        "direct_headless_software",
        false,
        true,
        &headless_flags,
        false,
        &opts,
    ));

    // 4. systemd-run --user --scope cgroup v2 confined worker:
    //    - First WITH DBUS_SESSION_BUS_ADDRESS removed (`env -u DBUS_SESSION_BUS_ADDRESS`) so
    //      Chromium cannot call systemd1 StartTransientUnit to escape the worker scope.
    //    - Also one diagnostic run WITH DBUS preserved to verify whether Chromium escapes.
    if systemd_run_available {
        runs.push(spawn_e5_worker(
            &exe,
            "systemd_scope_confined_default",
            true,
            true,
            &default_flags,
            has_wayland,
            &opts,
        ));
        runs.push(spawn_e5_worker(
            &exe,
            "systemd_scope_confined_headless_software",
            true,
            true,
            &headless_flags,
            false,
            &opts,
        ));
        runs.push(spawn_e5_worker(
            &exe,
            "systemd_scope_with_dbus_escape_check",
            true,
            false,
            &default_flags,
            has_wayland,
            &opts,
        ));
    }

    let all_ok = runs
        .iter()
        .all(|r| r.exit_code == Some(0) && r.worker_report.is_some());
    let report = E5CoordinatorReport {
        probe: "E5",
        status: if all_ok { "pass" } else { "fail" },
        note_shared_libcef_coordinator: "Parent coordinator binary dynamically links libcef.so (without initializing CEF), so libcef.so read-only Pss_File is shared with the child; cgroup memory.current/peak and scripts/ram-probe solo Python invocation provide unshared standalone floor.",
        systemd_run_available,
        runs,
    };
    emit_json_report(&report, &opts)?;
    ensure!(all_ok, "one or more E5 worker runs failed");
    Ok(())
}

fn spawn_e5_worker(
    exe: &Path,
    label: &str,
    use_systemd_scope: bool,
    strip_dbus_in_child: bool,
    extra_flags: &[String],
    keep_wayland: bool,
    opts: &ProbeOptions,
) -> E5RunEntry {
    let started = Instant::now();
    let home = match tempfile::Builder::new()
        .prefix("omasium-e5-")
        .tempdir_in("/tmp")
    {
        Ok(d) => d,
        Err(e) => {
            return E5RunEntry {
                label: label.to_owned(),
                confined_with_systemd_scope: use_systemd_scope,
                scope_unit: None,
                flags: extra_flags.to_vec(),
                wall_ms: started.elapsed().as_millis() as u64,
                exit_code: None,
                worker_report: None,
                error: Some(format!("failed to create disposable root: {e}")),
            };
        }
    };
    let root = home.path();
    let scope_unit = use_systemd_scope.then(|| {
        format!(
            "omasium-probe-e5-{}-{}.scope",
            std::process::id(),
            label.replace('_', "-")
        )
    });

    let mut cmd = if let Some(ref unit) = scope_unit {
        let mut c = Command::new("systemd-run");
        c.args([
            "--user",
            "--scope",
            "--quiet",
            &format!("--unit={unit}"),
            "-p",
            "MemoryAccounting=yes",
            "--",
        ]);
        if strip_dbus_in_child {
            c.args(["env", "-u", "DBUS_SESSION_BUS_ADDRESS"]);
        }
        c.arg(exe);
        c
    } else {
        let mut c = Command::new(exe);
        if strip_dbus_in_child {
            c.env_remove("DBUS_SESSION_BUS_ADDRESS");
        }
        c
    };

    cmd.env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("LANGUAGE", "en_US")
        .env_remove("DISPLAY");
    if keep_wayland {
        omasium::apply_wayland_cef_gpu_env(&mut cmd);
    } else {
        cmd.env_remove("WAYLAND_DISPLAY");
        cmd.env_remove("WAYLAND_SOCKET");
    }

    cmd.args([
        "--probe-ram",
        "e5-worker",
        "--json",
        &format!("--worker-label={label}"),
        &format!("--width={}", opts.width),
        &format!("--height={}", opts.height),
        &format!("--settle-ms={}", opts.settle_ms),
        &format!("--cpu-window-ms={}", opts.cpu_window_ms),
        "--hide-after-ms=2000",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-sync",
        "--no-first-run",
    ]);
    cmd.args(extra_flags);

    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            return E5RunEntry {
                label: label.to_owned(),
                confined_with_systemd_scope: use_systemd_scope,
                scope_unit,
                flags: extra_flags.to_vec(),
                wall_ms: started.elapsed().as_millis() as u64,
                exit_code: None,
                worker_report: None,
                error: Some(format!("spawn failed: {e}")),
            };
        }
    };

    let exit_code = output.status.code();
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let stderr_str = String::from_utf8_lossy(&output.stderr);
    let parsed = serde_json::from_str::<serde_json::Value>(stdout_str.trim()).ok();
    let error = if output.status.success() && parsed.is_some() {
        None
    } else {
        Some(format!(
            "exit={exit_code:?}; stderr_tail={}",
            stderr_str
                .lines()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join(" | ")
        ))
    };

    E5RunEntry {
        label: label.to_owned(),
        confined_with_systemd_scope: use_systemd_scope,
        scope_unit,
        flags: extra_flags.to_vec(),
        wall_ms: started.elapsed().as_millis() as u64,
        exit_code,
        worker_report: parsed,
        error,
    }
}

// ============================================================================
// Entry point after `cef::initialize()`
// ============================================================================

pub fn run(root_cache_path: &Path) -> Result<()> {
    let opts = ProbeOptions::from_env()?;
    ensure!(
        pages::register(),
        "could not register local omasium:// pages"
    );

    let case = opts.case.clone();
    let opts_worker = opts.clone();
    let root_path = root_cache_path.to_path_buf();

    let (result_tx, result_rx) = mpsc::channel::<Result<serde_json::Value>>();
    let worker = thread::Builder::new()
        .name("omasium-ram-probe".into())
        .spawn(move || {
            let ui = UiClient::new();
            let res = match case.as_str() {
                "b1" => run_b1(&ui, &opts_worker),
                "e1" => run_e1(&ui, &opts_worker),
                "e2" => run_e2(&ui, &opts_worker),
                "e3" => run_e3(&ui, &opts_worker, &root_path),
                "e4" => run_e4(&ui, &opts_worker),
                "e5-worker" => run_e5_worker(&ui, &opts_worker),
                other => Err(anyhow!(
                    "unknown --probe-ram case {other:?} (expected: b1, e1, e2, e3, e4, e5, e5-worker)"
                )),
            };
            ui.shutdown_all();
            let _ = result_tx.send(res);
        })
        .context("failed to spawn ram probe orchestrator thread")?;

    run_message_loop();

    let _ = worker.join();
    let report = result_rx
        .recv_timeout(Duration::from_secs(5))
        .context("ram probe worker exited without reporting result")??;
    emit_json_report(&report, &opts)?;
    Ok(())
}
