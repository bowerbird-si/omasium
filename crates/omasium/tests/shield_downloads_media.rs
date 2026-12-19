//! Automated end-to-end CEF 158 integration tests for Phase 5.2B:
//!
//! - Live `omasium-shield` pipeline inside `omasium-cef` (`BWB-1662`, `BWB-1663`):
//!   Layer 1 URL hygiene (tracking-param stripping, bounce-tracker debouncing,
//!   localhost/loopback HTTPS-First exemption), Layer 2 network blocking (`RV_CANCEL`),
//!   live blocked log, 0 ms `200 OK` `$redirect` surrogates (`noopjs`, `1x1.gif`,
//!   `noop-gtag`), `$csp` enforcement, Layer 4 pre-parse scriptlets and `/youtubei/v1/player`
//!   JSON pruning via `CefResponseFilter`, Layer 5 zero-flash cosmetic CSS, incremental
//!   generic hiding, Element Zapper, `AllowShieldHost`, and `ShieldMode::Off` toggle reload
//!   with zero blocks.
//! - Live `CefDownloadHandler` (`BWB-1502`): download completion with Linux
//!   `user.xdg.origin.url` provenance xattr, non-executable script hygiene, Private
//!   view xattr & history exclusion, and throttled Pause/Resume/Cancel deleting partial
//!   `.crdownload` files cleanly.
//! - Live Audio playback detection & `CefBrowserHost::SetAudioMuted` toggle (`BWB-1502`).

#![cfg(all(feature = "cef", target_os = "linux"))]

#[path = "../src/shell/host_protocol.rs"]
mod host_protocol;

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use host_protocol::{
    DOWNLOADS_DIR_ENV, EXTENDED_EVENTS_ENV, HelperExtensionEvent, HelperMessage, HelperPacket,
    HostCommand, MULTI_TAB_ENV, SHIELD_CUSTOM_FILTERS_ENV, SHIELD_EXTRA_RULES_ENV, ShieldMode,
};
use omasium::{Control, Event, PageLayout, Route, Update, pixel_bytes, receive, send};

const HELPER: &str = env!("CARGO_BIN_EXE_omasium-cef");

/// Serialize real CEF browser spawns so peak RAM stays modest on 16 GiB hosts.
static CEF_SERIAL: Mutex<()> = Mutex::new(());

// ============================================================================
// Local Loopback HTTP Test Server
// ============================================================================

struct ServerState {
    tracker_hits: AtomicUsize,
    surrogate_hits: AtomicUsize,
    pixel_hits: AtomicUsize,
    youtube_hits: AtomicUsize,
    sample_payload: Vec<u8>,
    reports: Mutex<Vec<serde_json::Value>>,
    report_cv: Condvar,
    stop: AtomicBool,
}

struct TestHttpServer {
    port: u16,
    state: Arc<ServerState>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestHttpServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback test server");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking accept");
        let port = listener.local_addr().unwrap().port();

        let mut sample_payload = Vec::with_capacity(64 * 1024);
        for i in 0..(64 * 1024) {
            sample_payload.push(((i * 31 + 7) & 0xff) as u8);
        }

        let state = Arc::new(ServerState {
            tracker_hits: AtomicUsize::new(0),
            surrogate_hits: AtomicUsize::new(0),
            pixel_hits: AtomicUsize::new(0),
            youtube_hits: AtomicUsize::new(0),
            sample_payload,
            reports: Mutex::new(Vec::new()),
            report_cv: Condvar::new(),
            stop: AtomicBool::new(false),
        });

        let accept_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("omasium-test-http".into())
            .spawn(move || {
                while !accept_state.stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let conn_state = Arc::clone(&accept_state);
                            let _ =
                                thread::spawn(move || handle_http_connection(stream, conn_state));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
            .expect("spawn test http server");

        Self {
            port,
            state,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn report_count(&self) -> usize {
        self.state.reports.lock().unwrap().len()
    }

    fn wait_for_report(&self, after_index: usize, timeout: Duration) -> serde_json::Value {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.reports.lock().unwrap();
        loop {
            if guard.len() > after_index {
                return guard[after_index].clone();
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for page report #{after_index} (have {} reports)",
                guard.len()
            );
            let (next, _) = self.state.report_cv.wait_timeout(guard, remaining).unwrap();
            guard = next;
        }
    }
}

impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_http_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or(target);

    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = val.trim().parse().unwrap_or(0);
        }
    }

    let mut body = vec![0u8; content_length.min(1024 * 1024)];
    if !body.is_empty() && reader.read_exact(&mut body).is_err() {
        return;
    }

    match (method, path) {
        ("POST", "/report") => {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&body) {
                let mut reports = state.reports.lock().unwrap();
                reports.push(val);
                state.report_cv.notify_all();
            }
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                b"{\"ok\":true}",
            );
        }
        ("GET", "/shield-test") => {
            let html = shield_test_html();
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                html.as_bytes(),
            );
        }
        ("GET", "/hygiene") | ("GET", "/debounced") => {
            let html = format!(
                "<!doctype html><html><head><title>hygiene:{target}</title></head><body>ok</body></html>"
            );
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                html.as_bytes(),
            );
        }
        ("GET", "/ads/tracker.js") => {
            state.tracker_hits.fetch_add(1, Ordering::Relaxed);
            write_http_response(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                &[],
                b"window.__trackerExecuted = true;\n",
            );
        }
        ("GET", "/ads/surrogate.js") => {
            state.surrogate_hits.fetch_add(1, Ordering::Relaxed);
            write_http_response(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                &[],
                b"window.__realSurrogateServerHit = true;\n",
            );
        }
        ("GET", "/ads/gtag.js") => {
            state.surrogate_hits.fetch_add(1, Ordering::Relaxed);
            write_http_response(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                &[],
                b"window.__realGtagServerHit = true;\n",
            );
        }
        ("GET", "/ads/pixel.gif") => {
            state.pixel_hits.fetch_add(1, Ordering::Relaxed);
            write_http_response(
                &mut stream,
                "200 OK",
                "image/gif",
                &[],
                b"RAW_UNBLOCKED_PIXEL_DATA",
            );
        }
        ("GET", "/youtubei/v1/player") | ("POST", "/youtubei/v1/player") => {
            state.youtube_hits.fetch_add(1, Ordering::Relaxed);
            let payload = serde_json::json!({
                "playabilityStatus": { "status": "OK" },
                "videoDetails": {
                    "videoId": "dQw4w9WgXcQ",
                    "title": "Omasium Real CEF Test Video",
                    "lengthSeconds": "213"
                },
                "streamingData": {
                    "formats": [{ "itag": 18, "mimeType": "video/mp4" }]
                },
                "adPlacements": [{ "adPlacementRenderer": { "kind": "preroll" } }],
                "playerAds": [{ "playerLegacyDesktopWatchAdsRenderer": {} }],
                "adSlots": [{ "adSlotRenderer": { "id": "slot-1" } }]
            });
            let bytes = serde_json::to_vec(&payload).unwrap();
            write_http_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                &[],
                &bytes,
            );
        }
        ("GET", "/csp-test") => {
            let html = r#"<!doctype html><html><head><title>csp-test</title>
<script>window.__inlineExecuted = true;</script>
<script src="/csp-probe.js"></script>
</head><body>csp</body></html>"#;
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                html.as_bytes(),
            );
        }
        ("GET", "/csp-probe.js") => {
            let js = r#"fetch("/report", {
  method: "POST",
  headers: { "Content-Type": "application/json" },
  body: JSON.stringify({ kind: "csp", inlineExecuted: Boolean(window.__inlineExecuted) })
});"#;
            write_http_response(
                &mut stream,
                "200 OK",
                "application/javascript; charset=utf-8",
                &[],
                js.as_bytes(),
            );
        }
        ("GET", "/download/sample.bin") => {
            write_http_response(
                &mut stream,
                "200 OK",
                "application/octet-stream",
                &[("Content-Disposition", "attachment; filename=\"sample.bin\"")],
                &state.sample_payload,
            );
        }
        ("GET", "/download/script.sh") => {
            write_http_response(
                &mut stream,
                "200 OK",
                "application/x-sh",
                &[("Content-Disposition", "attachment; filename=\"script.sh\"")],
                b"#!/bin/sh\necho never-auto-exec\n",
            );
        }
        ("GET", "/download/slow.bin") => {
            let total_size: usize = 2 * 1024 * 1024;
            let header = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: application/octet-stream\r\n\
                 Content-Disposition: attachment; filename=\"slow.bin\"\r\n\
                 Content-Length: {total_size}\r\n\
                 Cache-Control: no-store\r\n\
                 Connection: close\r\n\r\n"
            );
            if stream.write_all(header.as_bytes()).is_err() {
                return;
            }
            let chunk = vec![0xABu8; 16 * 1024];
            let mut sent = 0;
            while sent < total_size && !state.stop.load(Ordering::Relaxed) {
                let to_send = (total_size - sent).min(chunk.len());
                if stream.write_all(&chunk[..to_send]).is_err() {
                    return;
                }
                let _ = stream.flush();
                sent += to_send;
                thread::sleep(Duration::from_millis(60));
            }
        }
        ("GET", "/audio-test") => {
            let wav_b64 = generate_test_wav_base64();
            let html = format!(
                r#"<!doctype html><html><head><title>audio-test</title></head><body>
<audio id="player" autoplay loop src="data:audio/wav;base64,{wav_b64}"></audio>
<script>
const p = document.getElementById("player");
if (p) {{ p.volume = 0.5; p.play().catch(() => {{}}); }}
</script></body></html>"#
            );
            write_http_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                html.as_bytes(),
            );
        }
        _ => {
            write_http_response(
                &mut stream,
                "404 Not Found",
                "text/plain",
                &[],
                b"not found",
            );
        }
    }
}

fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn shield_test_html() -> String {
    r#"<!doctype html>
<html>
<head>
  <meta charset="utf-8">
  <title>shield-test</title>
  <script>
    window.__seenPreParse = (typeof window.__omasiumPreParse === "undefined")
      ? null
      : window.__omasiumPreParse;
  </script>
</head>
<body>
  <div id="domain-ad-slot" class="domain-ad-slot">DOMAIN AD SLOT</div>
  <div id="ad-slot" class="ad-slot">AD SLOT</div>
  <div id="cookie-banner" class="cookie-consent-banner">COOKIE BANNER</div>
  <div id="zappable-promo" class="zappable-promo">ZAPPABLE PROMO</div>
  <script>
    window.__domainAdHiddenAtParse =
      getComputedStyle(document.getElementById("domain-ad-slot")).display === "none";
    (async function() {
      const loadScript = (src) => new Promise((resolve) => {
        const s = document.createElement("script");
        s.src = src;
        s.onload = () => resolve(true);
        s.onerror = () => resolve(false);
        document.head.appendChild(s);
      });

      const trackerLoaded = await loadScript("/ads/tracker.js");
      const surrogateScriptOk = await loadScript("/ads/surrogate.js");
      const gtagScriptOk = await loadScript("/ads/gtag.js");
      let gtagCallbackFired = false;
      if (typeof window.gtag === "function") {
        gtagCallbackFired = await new Promise((resolve) => {
          let done = false;
          window.gtag("event", "checkout", {
            event_callback: () => { if (!done) { done = true; resolve(true); } }
          });
          setTimeout(() => { if (!done) { done = true; resolve(false); } }, 200);
        });
      }

      let surrogateStatus = 0;
      let surrogateHeader = null;
      let surrogateBody = "";
      try {
        const r = await fetch("/ads/surrogate.js");
        surrogateStatus = r.status;
        surrogateHeader = r.headers.get("X-Omasium-Shield-Surrogate");
        surrogateBody = await r.text();
      } catch (_) {}

      let pixelImgLoaded = await new Promise((resolve) => {
        const img = new Image();
        img.onload = () => resolve({ ok: true, w: img.naturalWidth, h: img.naturalHeight });
        img.onerror = () => resolve({ ok: false, w: 0, h: 0 });
        img.src = "/ads/pixel.gif";
      });

      let pixelStatus = 0;
      let pixelBytes = 0;
      try {
        const r = await fetch("/ads/pixel.gif");
        pixelStatus = r.status;
        pixelBytes = (await r.arrayBuffer()).byteLength;
      } catch (_) {}

      let yt = {};
      try {
        const r = await fetch("/youtubei/v1/player");
        yt = await r.json();
      } catch (_) {}

      // Allow the async incremental generic cosmetic CDP round-trip a brief window to settle.
      for (let i = 0; i < 10; i++) {
        if (getComputedStyle(document.getElementById("ad-slot")).display === "none") {
          break;
        }
        await new Promise((r) => setTimeout(r, 25));
      }

      const domainAdDisplay = getComputedStyle(document.getElementById("domain-ad-slot")).display;
      const adSlotDisplay = getComputedStyle(document.getElementById("ad-slot")).display;
      const cookieBannerDisplay = getComputedStyle(document.getElementById("cookie-banner")).display;
      const zappableDisplay = getComputedStyle(document.getElementById("zappable-promo")).display;

      const report = {
        kind: "shield",
        seenPreParse: window.__seenPreParse,
        domainAdHiddenAtParse: Boolean(window.__domainAdHiddenAtParse),
        domainAdDisplay,
        trackerLoaded,
        trackerExecuted: Boolean(window.__trackerExecuted),
        surrogateScriptOk,
        gtagScriptOk,
        gtagCallbackFired,
        realSurrogateServerHit: Boolean(window.__realSurrogateServerHit),
        surrogateStatus,
        surrogateHeader,
        surrogateBody,
        pixelStatus,
        pixelBytes,
        pixelImgOk: pixelImgLoaded.ok,
        pixelImgW: pixelImgLoaded.w,
        pixelImgH: pixelImgLoaded.h,
        adSlotDisplay,
        cookieBannerDisplay,
        zappableDisplay,
        ytHasAdPlacements: Object.prototype.hasOwnProperty.call(yt, "adPlacements"),
        ytHasPlayerAds: Object.prototype.hasOwnProperty.call(yt, "playerAds"),
        ytHasAdSlots: Object.prototype.hasOwnProperty.call(yt, "adSlots"),
        ytVideoTitle: yt.videoDetails ? yt.videoDetails.title : null,
        ytHasStreamingData: Boolean(yt.streamingData && Array.isArray(yt.streamingData.formats)),
      };

      await fetch("/report", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(report),
      });
    })();
  </script>
</body>
</html>"#
        .to_owned()
}

/// Generate a valid 2-second 8 kHz 8-bit mono PCM WAV tone encoded in base64.
fn generate_test_wav_base64() -> String {
    let sample_rate: u32 = 8000;
    let num_samples: u32 = sample_rate * 2;
    let data_len = num_samples;
    let riff_len = 36 + data_len;

    let mut wav = Vec::with_capacity((44 + data_len) as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes()); // byte rate
    wav.extend_from_slice(&1u16.to_le_bytes()); // block align
    wav.extend_from_slice(&8u16.to_le_bytes()); // 8-bit unsigned
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..num_samples {
        let phase = (i as f32) * 2.0 * std::f32::consts::PI * 440.0 / (sample_rate as f32);
        let sample = (128.0 + 48.0 * phase.sin()).clamp(0.0, 255.0) as u8;
        wav.push(sample);
    }
    base64_encode(&wav)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ============================================================================
// Live Multi-Tab `omasium-cef` Harness
// ============================================================================

struct LiveMultiTabHarness {
    socket: UnixStream,
    child: Child,
    _home: tempfile::TempDir,
    downloads_dir: PathBuf,
    custom_filters_path: PathBuf,
    stderr_path: PathBuf,
    rx: mpsc::Receiver<HelperPacket>,
    packets: Vec<HelperPacket>,
}

impl LiveMultiTabHarness {
    fn start(extra_rules: Option<&str>) -> Self {
        let home = tempfile::Builder::new()
            .prefix("omasium-52b-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = home.path();
        let downloads_dir = root.join("downloads");
        fs::create_dir_all(&downloads_dir).unwrap();
        let custom_filters_path = root.join("custom-filters.txt");
        let stdout_path = root.join("stdout.log");
        let stderr_path = root.join("stderr.log");
        let stdout_file = File::create(&stdout_path).unwrap();
        let stderr_file = File::create(&stderr_path).unwrap();

        let (socket, peer) = UnixStream::pair().unwrap();

        let mut command = Command::new(HELPER);
        command
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("LANGUAGE", "en_US")
            .env(MULTI_TAB_ENV, "1")
            .env(EXTENDED_EVENTS_ENV, "1")
            .env(DOWNLOADS_DIR_ENV, &downloads_dir)
            .env(SHIELD_CUSTOM_FILTERS_ENV, &custom_filters_path)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("LD_LIBRARY_PATH")
            .args([
                "--live",
                "--ozone-platform=headless",
                "--disable-gpu",
                "--autoplay-policy=no-user-gesture-required",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--no-first-run",
            ]);

        if let Some(rules) = extra_rules {
            let rules_path = root.join("extra-rules.txt");
            fs::write(&rules_path, rules).unwrap();
            command.env(SHIELD_EXTRA_RULES_ENV, &rules_path);
        }

        let child = command
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .expect("spawn omasium-cef --live");

        let reader_stream = socket.try_clone().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("omasium-52b-rx".into())
            .spawn(move || {
                let mut reader = BufReader::new(reader_stream);
                while let Ok(packet) = receive::<HelperPacket>(&mut reader) {
                    if let HelperPacket::Core(HelperMessage::ViewEvent {
                        event:
                            Event {
                                kind:
                                    Update::Paint { width, height, .. }
                                    | Update::PopupPaint { width, height, .. },
                                ..
                            },
                        ..
                    }) = &packet
                    {
                        let Ok(n) = pixel_bytes(*width, *height) else {
                            break;
                        };
                        let mut scratch = vec![0u8; n];
                        if reader.read_exact(&mut scratch).is_err() {
                            break;
                        }
                    }
                    if tx.send(packet).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn packet reader");

        Self {
            socket,
            child,
            _home: home,
            downloads_dir,
            custom_filters_path,
            stderr_path,
            rx,
            packets: Vec::new(),
        }
    }

    fn send(&self, cmd: &HostCommand) {
        send(&self.socket, cmd).expect("send HostCommand");
    }

    fn create_view(&mut self, view_id: u64, route: Route) {
        self.create_profile_view(view_id, route, false, None);
    }

    fn create_profile_view(
        &mut self,
        view_id: u64,
        route: Route,
        is_private: bool,
        profile_storage_key: Option<String>,
    ) {
        self.send(&HostCommand::CreateView {
            is_private,
            profile_storage_key,
            view_id,
            route,
            layout: PageLayout::from_view(1, 960, 640, 1.0),
            target_fps: 30,
            initially_hidden: false,
            a11y_enabled: false,
        });
        self.wait_packet(Duration::from_secs(15), |pkt| {
            matches!(
                pkt,
                HelperPacket::Core(HelperMessage::ViewCreated { view_id: id }) if *id == view_id
            )
        });
    }

    #[track_caller]
    fn wait_packet<F>(&mut self, timeout: Duration, mut pred: F) -> HelperPacket
    where
        F: FnMut(&HelperPacket) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
                panic!(
                    "timed out waiting for expected HelperPacket (seen {} packets).\nstderr:\n{}",
                    self.packets.len(),
                    stderr
                );
            }
            match self.rx.recv_timeout(remaining) {
                Ok(pkt) => {
                    let matched = pred(&pkt);
                    if matched {
                        return pkt;
                    }
                    self.packets.push(pkt);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
                    panic!("omasium-cef socket disconnected prematurely.\nstderr:\n{stderr}");
                }
            }
        }
    }

    fn drain_packets(&mut self) {
        while let Ok(pkt) = self.rx.try_recv() {
            self.packets.push(pkt);
        }
    }

    fn shutdown(mut self) {
        let _ = send(&self.socket, &HostCommand::Shutdown);
        let _ = self.socket.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                assert!(
                    status.success(),
                    "omasium-cef exited with {status}\nstderr:\n{}",
                    fs::read_to_string(&self.stderr_path).unwrap_or_default()
                );
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for LiveMultiTabHarness {
    fn drop(&mut self) {
        let _ = send(&self.socket, &HostCommand::Shutdown);
        let _ = self.socket.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_origin_url_xattr(path: &Path) -> Option<String> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let c_name = CString::new("user.xdg.origin.url").ok()?;
    let mut buf = vec![0u8; 4096];
    // SAFETY: `c_path` and `c_name` are valid NUL-terminated C strings and `buf` has `buf.len()` writable bytes.
    let rc = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if rc < 0 {
        return None;
    }
    buf.truncate(rc as usize);
    String::from_utf8(buf).ok()
}

// ============================================================================
// Integration Test 1: Full Live CEF 158 `omasium-shield` Pipeline
// ============================================================================

#[test]
fn cef_shield_blocks_trackers_surrogates_cosmetics_youtube_json_csp_zapper_and_off_toggle() {
    let _guard = CEF_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestHttpServer::start();

    let extra_rules = "\
! Test loopback Shield rules (matching dynamic loopback port via `^*`)
||127.0.0.1^*/ads/tracker.js
||127.0.0.1^*/ads/surrogate.js$script,xmlhttprequest,redirect=noopjs
||127.0.0.1^*/ads/gtag.js$script,redirect=noop-gtag
||127.0.0.1^*/ads/pixel.gif$image,xmlhttprequest,redirect=1x1.gif
||127.0.0.1^*/csp-test$csp=script-src 'self'
127.0.0.1##.domain-ad-slot
127.0.0.1##+js(set-constant, __omasiumPreParse, 42)
";

    let mut harness = LiveMultiTabHarness::start(Some(extra_rules));
    harness.create_view(1, Route::Web(server.url("/shield-test")));

    // 1. Verify Standard-mode blocking, 200 OK surrogates, pre-parse scriptlet,
    //    zero-flash cosmetics, and YouTube /youtubei/v1/player JSON pruning!
    let report = server.wait_for_report(0, Duration::from_secs(20));
    assert_eq!(report["kind"], "shield");
    assert_eq!(
        report["trackerLoaded"], false,
        "tracker script must be cancelled with RV_CANCEL: {report}"
    );
    assert_eq!(report["trackerExecuted"], false);
    assert_eq!(
        server.state.tracker_hits.load(Ordering::Relaxed),
        0,
        "blocked tracker must never hit the HTTP server"
    );

    assert_eq!(
        report["surrogateScriptOk"], true,
        "$redirect=noopjs script must load cleanly with 200 OK: {report}"
    );
    assert_eq!(
        report["gtagScriptOk"], true,
        "$redirect=noop-gtag script must load cleanly with 200 OK: {report}"
    );
    assert_eq!(
        report["gtagCallbackFired"], true,
        "noop-gtag surrogate must invoke event_callback so checkouts never stall: {report}"
    );
    assert_eq!(report["realSurrogateServerHit"], false);
    assert_eq!(report["surrogateStatus"], 200);
    assert_eq!(report["surrogateHeader"], "1");
    assert!(
        report["surrogateBody"]
            .as_str()
            .unwrap_or("")
            .contains("use strict"),
        "expected noopjs surrogate body, got: {report}"
    );
    assert_eq!(
        server.state.surrogate_hits.load(Ordering::Relaxed),
        0,
        "$redirect=noopjs must be served in-memory without hitting the server"
    );

    assert_eq!(report["pixelStatus"], 200);
    assert_eq!(
        report["pixelBytes"], 42,
        "$redirect=1x1.gif must serve 42-byte transparent GIF"
    );
    assert_eq!(report["pixelImgOk"], true);
    assert_eq!(report["pixelImgW"], 1);
    assert_eq!(report["pixelImgH"], 1);
    assert_eq!(server.state.pixel_hits.load(Ordering::Relaxed), 0);

    assert_eq!(
        report["domainAdHiddenAtParse"], true,
        "zero-flash domain cosmetic CSS must hide .domain-ad-slot BEFORE first paint: {report}"
    );
    assert_eq!(report["domainAdDisplay"], "none");
    assert_eq!(
        report["adSlotDisplay"], "none",
        "built-in EasyList ##.ad-slot incremental cosmetic rule must hide ad slot: {report}"
    );
    assert_eq!(
        report["cookieBannerDisplay"], "none",
        "built-in Fanboy Cookie ##.cookie-consent-banner must hide cookie modal: {report}"
    );
    assert_ne!(report["zappableDisplay"], "none");
    assert_eq!(
        report["seenPreParse"], 42,
        "pre-parse set-constant scriptlet must execute before inline <head><script>: {report}"
    );

    assert_eq!(
        report["ytHasAdPlacements"], false,
        "YouTube adPlacements must be pruned by CefResponseFilter: {report}"
    );
    assert_eq!(report["ytHasPlayerAds"], false);
    assert_eq!(report["ytHasAdSlots"], false);
    assert_eq!(
        report["ytVideoTitle"], "Omasium Real CEF Test Video",
        "real video metadata must survive YouTube JSON pruning: {report}"
    );
    assert_eq!(report["ytHasStreamingData"], true);

    // 2. Query live Shield log over host_protocol and verify entries.
    harness.send(&HostCommand::QueryShieldLog { view_id: 1 });
    let snap = harness.wait_packet(Duration::from_secs(10), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::ShieldLogSnapshot { view_id: 1, .. })
        )
    });
    if let HelperPacket::Extended(HelperExtensionEvent::ShieldLogSnapshot {
        mode,
        blocked_count,
        show_lowered_indicator,
        entries,
        ..
    }) = snap
    {
        assert_eq!(mode, ShieldMode::Standard);
        assert!(!show_lowered_indicator);
        assert!(
            blocked_count >= 4,
            "expected >=4 blocked/pruned events, got {blocked_count}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.layer == "network_block" && e.url.contains("/ads/tracker.js")),
            "missing network_block log entry: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.layer == "redirect_surrogate" && e.url.contains("/ads/surrogate.js")),
            "missing redirect_surrogate log entry: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.layer == "youtube_prune" && e.url.contains("/youtubei/v1/player")),
            "missing youtube_prune log entry: {entries:?}"
        );
    } else {
        unreachable!();
    }

    // 3. Test 1-click Element Zapper (`custom-filters.txt` + atomic ArcSwap rebuild).
    harness.send(&HostCommand::ZapSelector {
        view_id: 1,
        host: "127.0.0.1".into(),
        selector: ".zappable-promo".into(),
    });
    let zapped = harness.wait_packet(Duration::from_secs(10), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::ShieldCustomRuleApplied {
                view_id: 1,
                ..
            })
        )
    });
    assert!(matches!(
        zapped,
        HelperPacket::Extended(HelperExtensionEvent::ShieldCustomRuleApplied {
            ref filter_rule,
            ..
        }) if filter_rule == "127.0.0.1##.zappable-promo"
    ));
    let custom_txt = fs::read_to_string(&harness.custom_filters_path).unwrap();
    assert!(custom_txt.contains("127.0.0.1##.zappable-promo"));

    let next_idx = server.report_count();
    harness.send(&HostCommand::ViewControl {
        view_id: 1,
        control: Control::Reload,
    });
    let after_zap = server.wait_for_report(next_idx, Duration::from_secs(15));
    assert_eq!(
        after_zap["zappableDisplay"], "none",
        "zapped selector must remain hidden after reload via custom-filters.txt: {after_zap}"
    );

    // 4. Test Layer 1 URL Hygiene: tracking-param stripping + loopback HTTPS-First exemption
    //    + bounce-tracker debouncing without ever contacting l.facebook.com.
    let dirty_url = server.url("/hygiene?utm_source=newsletter&fbclid=xyz123&keep=ok");
    harness.send(&HostCommand::ViewControl {
        view_id: 1,
        control: Control::Navigate(Route::Web(dirty_url)),
    });
    let committed_clean = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Core(HelperMessage::ViewEvent {
                view_id: 1,
                event: Event {
                    kind: Update::Committed(Route::Web(u)),
                    ..
                },
            }) if u.contains("/hygiene")
        )
    });
    if let HelperPacket::Core(HelperMessage::ViewEvent {
        event: Event {
            kind: Update::Committed(Route::Web(u)),
            ..
        },
        ..
    }) = committed_clean
    {
        assert!(
            u.starts_with("http://127.0.0.1:"),
            "loopback must stay http:// (HTTPS-First exempt): {u}"
        );
        assert!(
            u.ends_with("/hygiene?keep=ok"),
            "tracking params must be stripped: {u}"
        );
    }

    let bounce_dest = format!(
        "http%3A%2F%2F127.0.0.1%3A{}%2Fdebounced%3Fgclid%3D999",
        server.port
    );
    let bounce_url = format!("http://l.facebook.com/l.php?u={bounce_dest}");
    harness.send(&HostCommand::ViewControl {
        view_id: 1,
        control: Control::Navigate(Route::Web(bounce_url)),
    });
    let committed_debounced = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Core(HelperMessage::ViewEvent {
                view_id: 1,
                event: Event {
                    kind: Update::Committed(Route::Web(u)),
                    ..
                },
            }) if u.contains("/debounced")
        )
    });
    if let HelperPacket::Core(HelperMessage::ViewEvent {
        event: Event {
            kind: Update::Committed(Route::Web(u)),
            ..
        },
        ..
    }) = committed_debounced
    {
        assert!(
            u.ends_with("/debounced"),
            "bounce tracker must unwrap directly to cleaned destination: {u}"
        );
    }

    // 5. Test `$csp=script-src 'self'` enforcement blocking inline script execution.
    let csp_idx = server.report_count();
    harness.send(&HostCommand::ViewControl {
        view_id: 1,
        control: Control::Navigate(Route::Web(server.url("/csp-test"))),
    });
    let csp_report = server.wait_for_report(csp_idx, Duration::from_secs(15));
    assert_eq!(csp_report["kind"], "csp");
    assert_eq!(
        csp_report["inlineExecuted"], false,
        "$csp=script-src 'self' must block inline script execution: {csp_report}"
    );

    // 6. Navigate back to /shield-test, verify AllowShieldHost allows subresources while
    //    keeping Standard cosmetics active, then toggle ShieldMode::Off -> auto-reloads with ZERO blocks!
    let pre_allow_idx = server.report_count();
    harness.send(&HostCommand::ViewControl {
        view_id: 1,
        control: Control::Navigate(Route::Web(server.url("/shield-test"))),
    });
    let _ = server.wait_for_report(pre_allow_idx, Duration::from_secs(15));

    server.state.tracker_hits.store(0, Ordering::Relaxed);
    let allow_idx = server.report_count();
    harness.send(&HostCommand::AllowShieldHost {
        host: "127.0.0.1".into(),
        on_site: "127.0.0.1".into(),
    });
    harness.send(&HostCommand::ViewControl {
        view_id: 1,
        control: Control::Reload,
    });
    let allow_report = server.wait_for_report(allow_idx, Duration::from_secs(15));
    assert_eq!(
        allow_report["trackerLoaded"], true,
        "AllowShieldHost must permit requests to the allowed host: {allow_report}"
    );
    assert_eq!(
        allow_report["domainAdDisplay"], "none",
        "AllowShieldHost keeps Standard-mode cosmetic protection active: {allow_report}"
    );

    server.state.tracker_hits.store(0, Ordering::Relaxed);
    server.state.surrogate_hits.store(0, Ordering::Relaxed);
    let off_idx = server.report_count();
    harness.send(&HostCommand::SetHostShieldMode {
        host: "127.0.0.1".into(),
        mode: ShieldMode::Off,
    });
    let off_report = server.wait_for_report(off_idx, Duration::from_secs(20));
    assert_eq!(
        off_report["trackerLoaded"], true,
        "ShieldMode::Off must allow tracker script to load: {off_report}"
    );
    assert_eq!(off_report["trackerExecuted"], true);
    assert!(
        server.state.tracker_hits.load(Ordering::Relaxed) >= 1,
        "ShieldMode::Off must let tracker hit server"
    );
    assert_eq!(
        off_report["realSurrogateServerHit"], true,
        "ShieldMode::Off must bypass $redirect surrogate: {off_report}"
    );
    assert_eq!(
        off_report["ytHasAdPlacements"], true,
        "ShieldMode::Off must bypass YouTube JSON pruning: {off_report}"
    );
    assert_ne!(
        off_report["adSlotDisplay"], "none",
        "ShieldMode::Off must bypass cosmetic hiding: {off_report}"
    );

    harness.send(&HostCommand::QueryShieldLog { view_id: 1 });
    let off_snap = harness.wait_packet(Duration::from_secs(10), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::ShieldLogSnapshot { view_id: 1, .. })
        )
    });
    if let HelperPacket::Extended(HelperExtensionEvent::ShieldLogSnapshot {
        mode,
        blocked_count,
        show_lowered_indicator,
        entries,
        ..
    }) = off_snap
    {
        assert_eq!(mode, ShieldMode::Off);
        assert!(show_lowered_indicator);
        assert_eq!(blocked_count, 0);
        assert!(entries.is_empty());
    }

    harness.shutdown();
}

// ============================================================================
// Integration Test 2: Live CEF 158 Downloads (Complete + xattr + Private + Cancel)
// ============================================================================

#[test]
fn cef_downloads_complete_with_xattr_private_exclusion_and_cancel_cleans_partial() {
    let _guard = CEF_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestHttpServer::start();
    let mut harness = LiveMultiTabHarness::start(None);

    // View 1: ordinary view; View 2: Private view.
    harness.create_view(1, Route::Journal);
    harness.create_profile_view(2, Route::Draft, true, None);

    // 1. Ordinary binary download completes cleanly with `user.xdg.origin.url` xattr.
    let sample_url = server.url("/download/sample.bin");
    harness.send(&HostCommand::StartDownload {
        view_id: 1,
        url: sample_url.clone(),
    });
    let started = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadStarted { view_id: 1, .. })
        )
    });
    let ordinary_id = match started {
        HelperPacket::Extended(HelperExtensionEvent::DownloadStarted {
            download_id,
            is_private,
            ..
        }) => {
            assert!(!is_private);
            download_id
        }
        _ => unreachable!(),
    };

    let completed = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadCompleted {
                download_id,
                ..
            }) if *download_id == ordinary_id
        )
    });
    if let HelperPacket::Extended(HelperExtensionEvent::DownloadCompleted {
        full_path,
        received_bytes,
        is_private,
        origin_xattr_written,
        ..
    }) = completed
    {
        assert!(!is_private);
        assert!(
            origin_xattr_written,
            "ordinary download must write user.xdg.origin.url xattr"
        );
        let path = PathBuf::from(&full_path);
        assert!(path.starts_with(&harness.downloads_dir));
        let disk_bytes = fs::read(&path).expect("read downloaded sample.bin");
        assert_eq!(disk_bytes, server.state.sample_payload);
        assert_eq!(received_bytes as usize, server.state.sample_payload.len());
        assert_eq!(
            read_origin_url_xattr(&path).as_deref(),
            Some(sample_url.as_str()),
            "user.xdg.origin.url xattr must match download URL"
        );
    }

    // 2. Shell script download must never acquire executable permission bits.
    let script_url = server.url("/download/script.sh");
    harness.send(&HostCommand::StartDownload {
        view_id: 1,
        url: script_url,
    });
    let script_done = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadCompleted {
                full_path,
                ..
            }) if full_path.ends_with("script.sh")
        )
    });
    if let HelperPacket::Extended(HelperExtensionEvent::DownloadCompleted { full_path, .. }) =
        script_done
    {
        let mode = fs::metadata(&full_path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o111,
            0,
            "downloaded scripts must never be executable"
        );
    }

    // 3. Private view download saves file cleanly WITHOUT `user.xdg.origin.url` xattr.
    harness.send(&HostCommand::StartDownload {
        view_id: 2,
        url: sample_url,
    });
    let priv_done = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadCompleted { view_id: 2, .. })
        )
    });
    if let HelperPacket::Extended(HelperExtensionEvent::DownloadCompleted {
        full_path,
        is_private,
        origin_xattr_written,
        ..
    }) = priv_done
    {
        assert!(is_private);
        assert!(
            !origin_xattr_written,
            "Private-window downloads MUST NEVER write user.xdg.origin.url xattr"
        );
        let path = PathBuf::from(&full_path);
        assert_eq!(fs::read(&path).unwrap(), server.state.sample_payload);
        assert_eq!(
            read_origin_url_xattr(&path),
            None,
            "Private download must have no user.xdg.origin.url xattr on disk"
        );
    }

    // 4. Throttled download: verify live Pause -> Resume -> mid-transfer Cancel deletes partial file!
    harness.send(&HostCommand::StartDownload {
        view_id: 1,
        url: server.url("/download/slow.bin"),
    });
    let slow_started = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadStarted {
                suggested_name,
                ..
            }) if suggested_name.contains("slow.bin")
        )
    });
    let (slow_id, slow_target_path) = match slow_started {
        HelperPacket::Extended(HelperExtensionEvent::DownloadStarted {
            download_id,
            full_path,
            ..
        }) => (download_id, PathBuf::from(full_path)),
        _ => unreachable!(),
    };

    // Wait for initial active progress so bytes are flowing.
    let _ = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadProgress {
                download_id,
                received_bytes,
                is_paused: false,
                ..
            }) if *download_id == slow_id && *received_bytes > 0
        )
    });

    // Pause mid-transfer and verify paused progress notification.
    harness.send(&HostCommand::PauseDownload {
        download_id: slow_id,
    });
    let _ = harness.wait_packet(Duration::from_secs(10), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadProgress {
                download_id,
                is_paused: true,
                ..
            }) if *download_id == slow_id
        )
    });

    // Resume briefly, then cancel mid-transfer!
    harness.send(&HostCommand::ResumeDownload {
        download_id: slow_id,
    });
    let _ = harness.wait_packet(Duration::from_secs(10), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadProgress {
                download_id,
                is_paused: false,
                ..
            }) if *download_id == slow_id
        )
    });

    harness.send(&HostCommand::CancelDownload {
        download_id: slow_id,
    });
    let cancelled = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::DownloadCancelled {
                download_id,
                ..
            }) if *download_id == slow_id
        )
    });
    if let HelperPacket::Extended(HelperExtensionEvent::DownloadCancelled {
        partial_removed,
        full_path,
        ..
    }) = cancelled
    {
        assert!(
            partial_removed,
            "mid-transfer cancel must remove partial files"
        );
        let crdownload = PathBuf::from(format!("{}.crdownload", slow_target_path.display()));
        let reported = PathBuf::from(&full_path);
        assert!(
            !slow_target_path.exists() && !crdownload.exists() && !reported.exists(),
            "partial download file must not remain on disk ({}, {}, {})",
            slow_target_path.display(),
            crdownload.display(),
            reported.display()
        );
    }

    harness.drain_packets();
    harness.shutdown();
}

// ============================================================================
// Integration Test 3: Live CEF 158 Audible Playback & `SetAudioMuted` Toggle
// ============================================================================

#[test]
fn cef_audio_playback_and_mute_toggle_emit_audio_state_events() {
    let _guard = CEF_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestHttpServer::start();
    let mut harness = LiveMultiTabHarness::start(None);

    harness.create_view(1, Route::Web(server.url("/audio-test")));

    // Verify passive audible playback detection fires without capturing/silencing speaker output.
    let audible_ev = harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::AudioStateChanged {
                view_id: 1,
                audible: true,
                muted: false,
                ..
            })
        )
    });
    assert!(matches!(
        audible_ev,
        HelperPacket::Extended(HelperExtensionEvent::AudioStateChanged {
            audible: true,
            muted: false,
            ..
        })
    ));

    // Toggle mute ON via CefBrowserHost::SetAudioMuted(true) and verify real CEF state readback.
    harness.send(&HostCommand::SetTabMuted {
        view_id: 1,
        muted: true,
    });
    let muted_ev = harness.wait_packet(Duration::from_secs(10), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::AudioStateChanged {
                view_id: 1,
                muted: true,
                ..
            })
        )
    });
    assert!(matches!(
        muted_ev,
        HelperPacket::Extended(HelperExtensionEvent::AudioStateChanged { muted: true, .. })
    ));

    // Toggle mute OFF via CefBrowserHost::SetAudioMuted(false) and verify real CEF state readback.
    harness.send(&HostCommand::SetTabMuted {
        view_id: 1,
        muted: false,
    });
    let unmuted_ev = harness.wait_packet(Duration::from_secs(10), |pkt| {
        matches!(
            pkt,
            HelperPacket::Extended(HelperExtensionEvent::AudioStateChanged {
                view_id: 1,
                muted: false,
                ..
            })
        )
    });
    assert!(matches!(
        unmuted_ev,
        HelperPacket::Extended(HelperExtensionEvent::AudioStateChanged { muted: false, .. })
    ));

    harness.shutdown();
}

#[test]
fn save_as_defers_until_owner_response_and_ignores_stale_replies() {
    let _guard = CEF_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let server = TestHttpServer::start();
    let mut harness = LiveMultiTabHarness::start(None);
    harness.create_profile_view(
        1,
        Route::Web(server.url("/hygiene")),
        false,
        Some("review-profile".into()),
    );
    // A named profile initializes its request context asynchronously. Wait for
    // the browser's first commit before issuing a user-initiated download.
    harness.wait_packet(Duration::from_secs(15), |pkt| {
        matches!(
            pkt,
            HelperPacket::Core(HelperMessage::ViewEvent {
                view_id: 1,
                event: Event {
                    kind: Update::Committed(Route::Web(_)),
                    ..
                }
            })
        )
    });
    harness.send(&HostCommand::ConfigureDownloads {
        download_dir: harness.downloads_dir.to_string_lossy().into_owned(),
        write_origin_xattr: true,
        ask_where: true,
    });
    let target = harness.downloads_dir.join("chosen.bin");
    for cancel in [true, false] {
        harness.send(&HostCommand::StartDownload {
            view_id: 1,
            url: server.url("/download/sample.bin"),
        });
        let prompt = harness.wait_packet(Duration::from_secs(10), |pkt| {
            matches!(
                pkt,
                HelperPacket::Extended(HelperExtensionEvent::ChooseDownloadPath { view_id: 1, .. })
            )
        });
        let HelperPacket::Extended(HelperExtensionEvent::ChooseDownloadPath {
            download_id, ..
        }) = prompt
        else {
            unreachable!()
        };
        assert!(!target.exists());
        let reply = |view_id, path| HostCommand::ResolveDownloadPath {
            download_id,
            view_id,
            path,
        };
        let selected = Some(target.to_string_lossy().into_owned());
        harness.send(&reply(99, selected.clone()));
        harness.send(&reply(1, if cancel { None } else { selected.clone() }));
        harness.send(&reply(1, selected));
        if cancel {
            harness.wait_packet(Duration::from_secs(10),|pkt|matches!(pkt,HelperPacket::Extended(HelperExtensionEvent::DownloadCancelled{download_id:id,..}) if *id==download_id));
            assert!(!target.exists());
        } else {
            harness.wait_packet(Duration::from_secs(10),|pkt|matches!(pkt,HelperPacket::Extended(HelperExtensionEvent::DownloadCompleted{download_id:id,..}) if *id==download_id));
            assert!(target.metadata().unwrap().len() > 0);
        }
    }
    harness.shutdown();
}
