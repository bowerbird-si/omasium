//! End-to-end Phase 2.4 integration tests wiring the real `omasium-cef --live`
//! accelerated Vulkan producer (`GpuFrameProducer` + `OnAcceleratedPaint`) over
//! the private `SOCK_SEQPACKET` + `SCM_RIGHTS` `FrameChannel` into GPUI's real
//! `OwnedFrameConsumer` and `OffscreenSurfaceRenderer`.
//!
//! Uses only local `omasium://` documents (`journal.html`, `draft.html`) and an
//! isolated private headless Sway compositor when exercising hardware DMA-BUF
//! presentation — never touches the user's display, remote pages, or system
//! installs.

#![cfg(all(feature = "cef", target_os = "linux"))]

use std::fs::{self, File};
use std::io::Read;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use gpui::{
    AtlasKey, Background, Bounds, ContentMask, Corners, Hsla, PlatformAtlas, PolychromeSprite,
    Quad, RenderImageParams, ScaledPixels, Scene, point, size,
};
use gpui_renderer_wgpu::OffscreenSurfaceRenderer;
use omasium::frame_channel::FrameChannel;
use omasium::frame_protocol::{
    ConsumerCapabilities, ConsumerMessage, DeviceIdentity, DocumentId, GeometryRevision,
    ModifierCapability, PoolRebuildReason, ProducerMessage, SessionId, SurfaceKind,
};
use omasium::gpu_surface::{GpuFrameConsumer, OwnedFrameConsumer, to_consumer_capabilities};
use omasium::{
    Control, Event, FRAME_SESSION_ID_ENV, FRAME_SOCKET_FD_ENV, PageLayout, Route, Update,
    pixel_bytes, receive, send,
};

const HELPER: &str = env!("CARGO_BIN_EXE_omasium-cef");

struct LiveHelperHarness {
    control: UnixStream,
    frames: FrameChannel,
    child: Child,
    _home: tempfile::TempDir,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    software_paints: Arc<AtomicUsize>,
    control_rx: async_channel::Receiver<Event>,
    frame_rx: async_channel::Receiver<ProducerMessage>,
    _control_thread: thread::JoinHandle<()>,
    _frame_thread: thread::JoinHandle<()>,
}

impl LiveHelperHarness {
    fn spawn(
        route: Route,
        layout: PageLayout,
        session: SessionId,
        caps: ConsumerCapabilities,
        wayland_env: Option<(&Path, &str)>,
    ) -> Self {
        let home = tempfile::Builder::new()
            .prefix("omasium-accel-live-")
            .tempdir_in("/tmp")
            .unwrap();
        let root = home.path();
        let stdout_path = root.join("stdout.log");
        let stderr_path = root.join("stderr.log");
        let stdout_file = File::create(&stdout_path).unwrap();
        let stderr_file = File::create(&stderr_path).unwrap();

        let (control, control_peer) = UnixStream::pair().unwrap();
        send(&control, &(route, layout)).unwrap();

        let (host_frame, child_frame) = FrameChannel::pair().unwrap();
        let child_inheritable = child_frame.dup_inheritable().unwrap();
        host_frame
            .send_consumer(&ConsumerMessage::Capabilities(caps))
            .unwrap();

        let mut command = Command::new(HELPER);
        command
            .env("HOME", root)
            .env("TMPDIR", root)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("LANGUAGE", "en_US")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("LD_LIBRARY_PATH")
            .env(
                FRAME_SOCKET_FD_ENV,
                child_inheritable.as_raw_fd().to_string(),
            )
            .env(FRAME_SESSION_ID_ENV, session.0.to_string())
            .args([
                "--live",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--no-first-run",
            ]);

        if let Some((runtime_dir, display)) = wayland_env {
            omasium::apply_wayland_cef_gpu_env(&mut command);
            command
                .env("XDG_RUNTIME_DIR", runtime_dir)
                .env("WAYLAND_DISPLAY", display)
                .args([
                    "--ozone-platform=wayland",
                    "--disable-features=WaylandFractionalScaleV1",
                ]);
        } else {
            command
                .env_remove("WAYLAND_DISPLAY")
                .args(["--ozone-platform=headless", "--disable-gpu"]);
        }

        let child = command
            .stdin(Stdio::from(OwnedFd::from(control_peer)))
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .unwrap();
        drop(child_inheritable);

        let control_reader = control.try_clone().unwrap();
        let software_paints = Arc::new(AtomicUsize::new(0));
        let sw_counter = Arc::clone(&software_paints);
        let (ctx, control_rx) = async_channel::unbounded();
        let _control_thread = thread::spawn(move || {
            let mut reader = std::io::BufReader::new(control_reader);
            while let Ok(event) = receive::<Event>(&mut reader) {
                if let Update::Paint { width, height, .. } = event.kind {
                    sw_counter.fetch_add(1, Ordering::Relaxed);
                    if let Ok(n) = pixel_bytes(width, height) {
                        let mut scratch = vec![0u8; n];
                        if reader.read_exact(&mut scratch).is_err() {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                if ctx.send_blocking(event).is_err() {
                    break;
                }
            }
        });

        let frame_reader = host_frame.try_clone().unwrap();
        let (ftx, frame_rx) = async_channel::unbounded();
        let _frame_thread = thread::spawn(move || {
            while let Ok(msg) = frame_reader.recv_producer() {
                if ftx.send_blocking(msg).is_err() {
                    break;
                }
            }
        });

        Self {
            control,
            frames: host_frame,
            child,
            _home: home,
            stdout_path,
            stderr_path,
            software_paints,
            control_rx,
            frame_rx,
            _control_thread,
            _frame_thread,
        }
    }

    fn send_control(&self, cmd: &Control) {
        send(&self.control, cmd).unwrap();
    }

    fn send_frame_control(&self, msg: &ConsumerMessage) {
        self.frames.send_consumer(msg).unwrap();
    }

    fn recv_committed(&self, expected_doc: u64, expected_route: Route, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self.control_rx.recv_blocking_timeout(remaining) {
                Ok(event) => {
                    if let Update::Committed(route) = event.kind
                        && event.document == expected_doc
                    {
                        assert_eq!(route, expected_route);
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        panic!(
            "timed out waiting for Committed({expected_route:?}) doc={expected_doc}\nstdout:\n{}\nstderr:\n{}",
            fs::read_to_string(&self.stdout_path).unwrap_or_default(),
            fs::read_to_string(&self.stderr_path).unwrap_or_default(),
        );
    }

    fn recv_producer(&self, timeout: Duration) -> ProducerMessage {
        self.frame_rx
            .recv_blocking_timeout(timeout)
            .unwrap_or_else(|err| {
                panic!(
                    "timed out waiting for ProducerMessage ({err})\nstdout:\n{}\nstderr:\n{}",
                    fs::read_to_string(&self.stdout_path).unwrap_or_default(),
                    fs::read_to_string(&self.stderr_path).unwrap_or_default(),
                )
            })
    }

    fn software_paint_count(&self) -> usize {
        self.software_paints.load(Ordering::Relaxed)
    }

    fn shutdown_and_assert_clean(mut self) {
        self.frames.shutdown();
        let _ = self.control.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_secs(6);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!(
                    "omasium-cef did not exit cleanly within 6s\nstdout:\n{}\nstderr:\n{}",
                    fs::read_to_string(&self.stdout_path).unwrap_or_default(),
                    fs::read_to_string(&self.stderr_path).unwrap_or_default(),
                );
            }
            thread::sleep(Duration::from_millis(15));
        };
        let stdout = fs::read_to_string(&self.stdout_path).unwrap_or_default();
        let stderr = fs::read_to_string(&self.stderr_path).unwrap_or_default();
        assert!(
            status.success(),
            "omasium-cef failed with {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stdout.contains("CEF shut down cleanly"),
            "missing clean shutdown marker\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}

trait RecvTimeoutExt<T> {
    fn recv_blocking_timeout(&self, timeout: Duration) -> Result<T, &'static str>;
}

impl<T> RecvTimeoutExt<T> for async_channel::Receiver<T> {
    fn recv_blocking_timeout(&self, timeout: Duration) -> Result<T, &'static str> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.try_recv() {
                Ok(v) => return Ok(v),
                Err(async_channel::TryRecvError::Closed) => return Err("channel closed"),
                Err(async_channel::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        return Err("timeout");
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

struct PrivateSway {
    child: Child,
    runtime: tempfile::TempDir,
    display: String,
}

impl PrivateSway {
    fn try_start() -> Option<Self> {
        let runtime = tempfile::Builder::new()
            .prefix("omasium-sway-test.")
            .tempdir_in("/tmp")
            .ok()?;
        let conf = runtime.path().join("sway.conf");
        fs::write(
            &conf,
            "output * mode 960x640 scale 1\nxwayland disable\ndefault_border none\n",
        )
        .ok()?;
        let log = File::create(runtime.path().join("sway.log")).ok()?;
        let child = Command::new("sway")
            .args(["--unsupported-gpu", "-c", conf.to_str()?])
            .env("HOME", runtime.path())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("XDG_CONFIG_HOME", runtime.path().join("config"))
            .env("XDG_CACHE_HOME", runtime.path().join("cache"))
            .env("XDG_DATA_HOME", runtime.path().join("data"))
            .env("XDG_STATE_HOME", runtime.path().join("state"))
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/unused", runtime.path().display()),
            )
            .env("XDG_CURRENT_DESKTOP", "sway")
            .env("XDG_SESSION_TYPE", "wayland")
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "gles2")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .env_remove("SWAYSOCK")
            .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
            .stdout(Stdio::from(log.try_clone().ok()?))
            .stderr(Stdio::from(log))
            .spawn()
            .ok()?;

        let sock = runtime.path().join("wayland-1");
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            if fs::metadata(&sock)
                .map(|m| m.file_type().is_socket())
                .unwrap_or(false)
            {
                return Some(Self {
                    child,
                    runtime,
                    display: "wayland-1".into(),
                });
            }
            thread::sleep(Duration::from_millis(25));
        }
        None
    }
}

impl Drop for PrivateSway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn software_caps() -> ConsumerCapabilities {
    ConsumerCapabilities {
        device_name: "llvmpipe (LLVM 19)".into(),
        driver_name: "llvmpipe".into(),
        driver_info: "Mesa software".into(),
        backend: "Vulkan".into(),
        is_software_emulated: true,
        max_texture_dimension_2d: 8192,
        max_slots: 3,
        device_identity: None,
        has_external_memory_fd: false,
        has_external_memory_dma_buf: false,
        has_drm_format_modifier: false,
        has_external_semaphore_fd: false,
        has_queue_family_foreign: false,
        supported_bgra8_modifiers: Vec::new(),
        missing_guarantees: vec!["software adapter".into()],
    }
}

#[test]
fn accelerated_live_fails_closed_on_software_capabilities_without_cpu_fallback() {
    let session = SessionId(101);
    let layout = PageLayout::from_view(1, 800, 600, 1.0);
    let harness = LiveHelperHarness::spawn(Route::Journal, layout, session, software_caps(), None);

    let msg = harness.recv_producer(Duration::from_secs(8));
    match msg {
        ProducerMessage::AcceleratedUnavailable {
            session: got_session,
            reason,
            ..
        } => {
            assert_eq!(got_session, session);
            assert!(
                reason.contains("software adapter"),
                "unexpected unavailable reason: {reason}"
            );
        }
        other => panic!("expected AcceleratedUnavailable, got {other:?}"),
    }

    harness.recv_committed(1, Route::Journal, Duration::from_secs(8));
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        harness.software_paint_count(),
        0,
        "accelerated mode must never mask failure with software Update::Paint"
    );
    harness.shutdown_and_assert_clean();
}

#[test]
fn accelerated_live_fails_closed_on_device_uuid_mismatch_without_cpu_fallback() {
    let session = SessionId(102);
    let layout = PageLayout::from_view(1, 800, 600, 1.0);
    let mismatched_caps = ConsumerCapabilities {
        device_name: "Fake GPU".into(),
        driver_name: "fake".into(),
        driver_info: "fake".into(),
        backend: "Vulkan".into(),
        is_software_emulated: false,
        max_texture_dimension_2d: 8192,
        max_slots: 3,
        device_identity: Some(DeviceIdentity {
            vendor_id: 0xdead,
            device_id: 0xbeef,
            device_uuid: [0xEE; 16],
            driver_uuid: [0xDD; 16],
        }),
        has_external_memory_fd: true,
        has_external_memory_dma_buf: true,
        has_drm_format_modifier: true,
        has_external_semaphore_fd: false,
        has_queue_family_foreign: false,
        supported_bgra8_modifiers: vec![ModifierCapability {
            modifier: 0,
            plane_count: 1,
            sampled_importable: true,
            max_width: 8192,
            max_height: 8192,
        }],
        missing_guarantees: Vec::new(),
    };
    let harness = LiveHelperHarness::spawn(Route::Journal, layout, session, mismatched_caps, None);

    let msg = harness.recv_producer(Duration::from_secs(8));
    match msg {
        ProducerMessage::AcceleratedUnavailable {
            session: got_session,
            reason,
            ..
        } => {
            assert_eq!(got_session, session);
            assert!(
                reason.contains("Vulkan") || reason.contains("GPU") || reason.contains("UUID"),
                "unexpected unavailable reason: {reason}"
            );
        }
        other => panic!("expected AcceleratedUnavailable on UUID mismatch, got {other:?}"),
    }

    harness.recv_committed(1, Route::Journal, Duration::from_secs(8));
    thread::sleep(Duration::from_millis(250));
    assert_eq!(harness.software_paint_count(), 0);
    harness.shutdown_and_assert_clean();
}

#[test]
fn accelerated_live_fails_closed_on_incompatible_modifiers_without_cpu_fallback() {
    let renderer = OffscreenSurfaceRenderer::new().expect("offscreen renderer");
    let mut caps = to_consumer_capabilities(&renderer.capabilities());
    if !caps.supports_dmabuf_import() {
        return;
    }
    // Replace supported modifiers with an impossible vendor modifier.
    caps.supported_bgra8_modifiers = vec![ModifierCapability {
        modifier: 0x00fe_0000_0000_0001,
        plane_count: 1,
        sampled_importable: true,
        max_width: 8192,
        max_height: 8192,
    }];

    let session = SessionId(103);
    let layout = PageLayout::from_view(1, 800, 600, 1.0);
    let harness = LiveHelperHarness::spawn(Route::Journal, layout, session, caps, None);

    let msg = harness.recv_producer(Duration::from_secs(8));
    match msg {
        ProducerMessage::AcceleratedUnavailable {
            session: got_session,
            reason,
            ..
        } => {
            assert_eq!(got_session, session);
            assert!(
                reason.contains("modifier"),
                "expected modifier incompatibility reason, got: {reason}"
            );
        }
        other => panic!("expected AcceleratedUnavailable on modifier mismatch, got {other:?}"),
    }

    harness.recv_committed(1, Route::Journal, Duration::from_secs(8));
    thread::sleep(Duration::from_millis(250));
    assert_eq!(harness.software_paint_count(), 0);
    harness.shutdown_and_assert_clean();
}

#[test]
fn accelerated_live_fails_closed_when_helper_runs_headless_without_gpu() {
    let renderer = OffscreenSurfaceRenderer::new().expect("offscreen renderer");
    let caps = to_consumer_capabilities(&renderer.capabilities());
    if !caps.supports_dmabuf_import() {
        return;
    }

    // Valid hardware consumer capabilities, but helper runs with
    // `--ozone-platform=headless --disable-gpu`.
    let session = SessionId(104);
    let layout = PageLayout::from_view(1, 800, 600, 1.0);
    let harness = LiveHelperHarness::spawn(Route::Journal, layout, session, caps, None);

    let msg = harness.recv_producer(Duration::from_secs(8));
    match msg {
        ProducerMessage::AcceleratedUnavailable {
            session: got_session,
            reason,
            ..
        } => {
            assert_eq!(got_session, session);
            assert!(
                reason.contains("--disable-gpu") || reason.contains("headless"),
                "unexpected fail-closed reason: {reason}"
            );
        }
        other => panic!(
            "expected AcceleratedUnavailable when helper runs headless without GPU, got {other:?}"
        ),
    }

    harness.recv_committed(1, Route::Journal, Duration::from_secs(8));
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        harness.software_paint_count(),
        0,
        "accelerated mode must never leak software Update::Paint frames on headless fallback"
    );
    harness.shutdown_and_assert_clean();
}

fn build_overlay_scene(
    renderer: &OffscreenSurfaceRenderer,
    image_id: gpui::ImageId,
    width: u32,
    height: u32,
) -> Scene {
    let key = AtlasKey::Image(RenderImageParams {
        image_id,
        frame_index: 0,
    });
    let tile = renderer
        .atlas()
        .get_or_insert_with(key, &mut || {
            panic!("CPU RenderImage builder must never run for GPU surface")
        })
        .unwrap()
        .unwrap();
    let full = Bounds {
        origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
        size: size(ScaledPixels(width as f32), ScaledPixels(height as f32)),
    };
    let overlay = Bounds {
        origin: point(ScaledPixels(16.0), ScaledPixels(16.0)),
        size: size(ScaledPixels(40.0), ScaledPixels(40.0)),
    };
    let mut scene = Scene::default();
    scene.insert_primitive(PolychromeSprite {
        order: 0,
        pad: 0,
        tile,
        grayscale: false.into(),
        opacity: 1.0,
        bounds: full,
        content_mask: ContentMask { bounds: full },
        corner_radii: Corners::default(),
    });
    scene.insert_primitive(Quad {
        order: 0,
        border_style: gpui::BorderStyle::Solid,
        bounds: overlay,
        content_mask: ContentMask { bounds: full },
        background: Background::from(Hsla {
            h: 0.0,
            s: 0.0,
            l: 1.0,
            a: 1.0,
        }),
        border_color: Hsla::default(),
        corner_radii: Corners::default(),
        border_widths: Default::default(),
    });
    scene.finish();
    scene
}

fn count_approx_rgba(rgba: &[u8], expected: [u8; 4], tol: u8) -> usize {
    rgba.as_chunks::<4>()
        .0
        .iter()
        .filter(|px| {
            px[0].abs_diff(expected[0]) <= tol
                && px[1].abs_diff(expected[1]) <= tol
                && px[2].abs_diff(expected[2]) <= tol
                && px[3].abs_diff(expected[3]) <= tol
        })
        .count()
}

fn pixel_at(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * width + x) * 4) as usize;
    [rgba[i], rgba[i + 1], rgba[i + 2], rgba[i + 3]]
}

#[test]
fn accelerated_live_local_pages_end_to_end_navigation_resize_throttle_and_recovery() {
    let mut renderer = OffscreenSurfaceRenderer::new().expect("offscreen renderer");
    let caps = to_consumer_capabilities(&renderer.capabilities());
    if !caps.supports_dmabuf_import() {
        eprintln!(
            "skipping hardware accelerated live test: {}",
            caps.unavailable_reason().unwrap_or_default()
        );
        return;
    }

    let Some(sway) = PrivateSway::try_start() else {
        eprintln!("skipping hardware accelerated live test: private headless sway unavailable");
        return;
    };

    let session = SessionId(201);
    let initial_layout = PageLayout::from_view(1, 800, 600, 1.0);
    let registry = renderer.external_surfaces().clone();
    let atlas = renderer.atlas().clone();
    let mut consumer = OwnedFrameConsumer::new(
        registry.clone(),
        session,
        SurfaceKind::MainPage,
        GeometryRevision(1),
    );

    let harness = LiveHelperHarness::spawn(
        Route::Journal,
        initial_layout,
        session,
        caps.clone(),
        Some((sway.runtime.path(), &sway.display)),
    );

    let flush_outgoing = |consumer: &mut OwnedFrameConsumer, harness: &LiveHelperHarness| {
        for msg in consumer.drain_outgoing() {
            if matches!(
                msg,
                ConsumerMessage::RequestPoolRebuild {
                    reason: PoolRebuildReason::DeviceLost,
                    ..
                }
            ) {
                harness.send_frame_control(&ConsumerMessage::Capabilities(consumer.capabilities()));
            }
            harness.send_frame_control(&msg);
        }
    };

    let wait_for_presented = |consumer: &mut OwnedFrameConsumer,
                              harness: &LiveHelperHarness,
                              expected_w: u32,
                              expected_h: u32,
                              min_pool: u64| {
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            let msg = harness.recv_producer(deadline.saturating_duration_since(Instant::now()));
            let is_expected_pool = match &msg {
                ProducerMessage::FrameReady(f) => f.pool.0 >= min_pool,
                _ => true,
            };
            consumer
                .handle_producer_message(msg)
                .expect("consumer failed on real helper producer message");
            flush_outgoing(consumer, harness);
            if is_expected_pool && let Some((token, prev)) = consumer.acquire_next_token() {
                if let Some(old) = prev {
                    atlas.remove(&AtlasKey::Image(RenderImageParams {
                        image_id: old.image_id(),
                        frame_index: 0,
                    }));
                    registry.poll_device(true);
                    flush_outgoing(consumer, harness);
                }
                if token.width() == expected_w && token.height() == expected_h {
                    return token;
                }
            }
        }
        panic!(
            "timed out waiting for real GPU frame {expected_w}x{expected_h} (min_pool={min_pool})"
        );
    };

    // 1. Document 1: real `omasium://journal/` through CEF OnAcceleratedPaint -> GPUI wgpu!
    harness.recv_committed(1, Route::Journal, Duration::from_secs(10));
    consumer.set_document(DocumentId(1));
    let token_doc1 = wait_for_presented(&mut consumer, &harness, 800, 600, 1);

    let scene1 = build_overlay_scene(&renderer, token_doc1.image_id(), 800, 600);
    let rgba1 = renderer.render_scene_rgba(&scene1, 800, 600).unwrap();
    // `#f6f3eb` warm paper background of fixtures/journal.html (RGBA [246, 243, 235, 255]).
    let paper1 = count_approx_rgba(&rgba1, [246, 243, 235, 255], 4);
    assert!(
        paper1 > 100_000,
        "expected journal.html paper background (#f6f3eb), found only {paper1} pixels"
    );
    // `#db643e` red sun or `#efd5a2` sky in journal.html SVG illustration.
    let sky1 = count_approx_rgba(&rgba1, [239, 213, 162, 255], 6);
    assert!(
        sky1 > 5_000,
        "expected journal.html SVG sky (#efd5a2), found only {sky1} pixels"
    );
    // GPUI white overlay composited ON TOP at (32, 32).
    assert_eq!(pixel_at(&rgba1, 800, 32, 32), [255, 255, 255, 255]);
    assert_eq!(consumer.gpu_counters().cpu_upload_bytes, 0);
    assert_eq!(harness.software_paint_count(), 0);

    // 2. Navigation A -> B: `omasium://draft/` (document 2)
    harness.send_control(&Control::Navigate(Route::Draft));
    harness.recv_committed(2, Route::Draft, Duration::from_secs(10));
    if let Some(old) = consumer.set_document(DocumentId(2)) {
        renderer.atlas().remove(&AtlasKey::Image(RenderImageParams {
            image_id: old.image_id(),
            frame_index: 0,
        }));
        registry.poll_device(true);
    }
    flush_outgoing(&mut consumer, &harness);

    let token_doc2 = wait_for_presented(&mut consumer, &harness, 800, 600, 1);
    let scene2 = build_overlay_scene(&renderer, token_doc2.image_id(), 800, 600);
    let rgba2 = renderer.render_scene_rgba(&scene2, 800, 600).unwrap();
    // `draft.html` has `#f6f3eb` paper and NO `#efd5a2` SVG sky, plus `#21594c` green submit button!
    let paper2 = count_approx_rgba(&rgba2, [246, 243, 235, 255], 4);
    let sky2 = count_approx_rgba(&rgba2, [239, 213, 162, 255], 6);
    let btn2 = count_approx_rgba(&rgba2, [33, 89, 76, 255], 6);
    assert!(
        paper2 > 100_000,
        "draft.html paper pixels too low: {paper2}"
    );
    assert_eq!(
        sky2, 0,
        "stale journal.html SVG sky leaked into draft.html (found {sky2} pixels)!"
    );
    assert!(
        btn2 > 1_000,
        "expected draft.html #21594c submit button pixels, found {btn2}"
    );
    assert_eq!(consumer.gpu_counters().cpu_upload_bytes, 0);

    // 3. Navigation B -> A: `omasium://journal/` (document 3)
    harness.send_control(&Control::Navigate(Route::Journal));
    harness.recv_committed(3, Route::Journal, Duration::from_secs(10));
    if let Some(old) = consumer.set_document(DocumentId(3)) {
        renderer.atlas().remove(&AtlasKey::Image(RenderImageParams {
            image_id: old.image_id(),
            frame_index: 0,
        }));
        registry.poll_device(true);
    }
    flush_outgoing(&mut consumer, &harness);

    let token_doc3 = wait_for_presented(&mut consumer, &harness, 800, 600, 1);
    let scene3 = build_overlay_scene(&renderer, token_doc3.image_id(), 800, 600);
    let rgba3 = renderer.render_scene_rgba(&scene3, 800, 600).unwrap();
    let sky3 = count_approx_rgba(&rgba3, [239, 213, 162, 255], 6);
    assert!(
        sky3 > 5_000,
        "expected journal.html SVG sky on doc 3 after A->B->A, found {sky3}"
    );

    // 4. Resize (GeometryRevision 1 -> 2, 800x600 -> 900x550 -> fresh PoolAllocate)
    if let Some(old) = consumer.set_geometry(GeometryRevision(2)) {
        renderer.atlas().remove(&AtlasKey::Image(RenderImageParams {
            image_id: old.image_id(),
            frame_index: 0,
        }));
        registry.poll_device(true);
    }
    flush_outgoing(&mut consumer, &harness);
    harness.send_control(&Control::Resize(PageLayout::from_view(2, 900, 550, 1.0)));

    let token_resized = wait_for_presented(&mut consumer, &harness, 900, 550, 2);
    let scene_resized = build_overlay_scene(&renderer, token_resized.image_id(), 900, 550);
    let rgba_resized = renderer
        .render_scene_rgba(&scene_resized, 900, 550)
        .unwrap();
    assert!(count_approx_rgba(&rgba_resized, [246, 243, 235, 255], 4) > 100_000);
    assert_eq!(consumer.gpu_counters().cpu_upload_bytes, 0);

    // 5. Throttle hidden -> reveal requests fresh frame
    consumer.set_visible(false);
    flush_outgoing(&mut consumer, &harness);
    thread::sleep(Duration::from_millis(80));
    consumer.set_visible(true);
    flush_outgoing(&mut consumer, &harness);
    let token_revealed = wait_for_presented(&mut consumer, &harness, 900, 550, 2);
    let scene_rev = build_overlay_scene(&renderer, token_revealed.image_id(), 900, 550);
    let _ = renderer.render_scene_rgba(&scene_rev, 900, 550).unwrap();

    // 6. Simulated device loss -> rebuilds pool generation and presents fresh frame!
    let _ = registry.simulate_device_lost_for_test();
    let _ = consumer.sync_device_generation();
    flush_outgoing(&mut consumer, &harness);
    let token_recovered = wait_for_presented(&mut consumer, &harness, 900, 550, 3);
    let scene_rec = build_overlay_scene(&renderer, token_recovered.image_id(), 900, 550);
    let rgba_rec = renderer.render_scene_rgba(&scene_rec, 900, 550).unwrap();
    assert!(count_approx_rgba(&rgba_rec, [246, 243, 235, 255], 4) > 100_000);

    assert_eq!(consumer.gpu_counters().cpu_upload_bytes, 0);
    assert_eq!(harness.software_paint_count(), 0);
    assert!(
        consumer.stats().slots_released >= 3,
        "expected GPU-completion-gated slot releases, got {:?}",
        consumer.stats()
    );

    harness.shutdown_and_assert_clean();
}
