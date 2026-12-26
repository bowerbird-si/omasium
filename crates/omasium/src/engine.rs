//! The GPUI process can still start if the optional CEF package fails to load.
use crate::shell::host_protocol::{
    CEF_ROOT_CACHE_ENV, EXTENDED_EVENTS_ENV, HelperMessage, HelperPacket, HostCommand,
    INITIAL_BG_RGB_ENV, INITIAL_DARK_MODE_ENV, MULTI_TAB_ENV,
};
use omasium::diagnostics::{CefObservation, FrameCaseRequest, ObservedCallback};
use omasium::frame_channel::FrameChannel;
use omasium::frame_protocol::{ConsumerCapabilities, ConsumerMessage, ProducerMessage, SessionId};
use omasium::{
    Control, Event, FRAME_RATE_ENV, FRAME_SESSION_ID_ENV, FRAME_SOCKET_FD_ENV, MAX_FRAME_RATE,
    RenderMode, Update, pixel_bytes, receive, send,
};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, io};

fn helper() -> io::Result<Command> {
    let exe = env::current_exe()?.with_file_name("omasium-cef");
    if !exe.try_exists()? {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "build the engine helper with `cargo build --locked --features cef`",
        ));
    }
    Ok(Command::new(exe))
}

pub fn version() -> String {
    match helper().and_then(|mut cmd| cmd.arg("--version").output()) {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => "CEF not installed".into(),
        _ => "Unavailable · run --check-engine".into(),
    }
}

pub fn installed() -> bool {
    helper().is_ok()
}

fn persistent_cef_root_cache_dir() -> Option<PathBuf> {
    if env::var_os("OMASIUM_EPHEMERAL_CEF").is_some_and(|v| v != "0" && !v.is_empty()) {
        return None;
    }
    if let Some(explicit) = env::var_os(CEF_ROOT_CACHE_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    let base = if let Some(xdg) = env::var_os("XDG_DATA_HOME") {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            Some(p.join("omasium/cef-profiles"))
        } else {
            None
        }
    } else {
        None
    }
    .or_else(|| env::home_dir().map(|h| h.join(".local/share/omasium/cef-profiles")))?;

    // Avoid failing with CEF SingletonLock when a second Omasium instance runs
    // concurrently (e.g. a screenshot verification harness alongside a live browser).
    let lock_path = base.join("SingletonLock");
    if let Ok(target) = fs::read_link(&lock_path) {
        let target_str = target.to_string_lossy();
        if let Some((_, pid_str)) = target_str.rsplit_once('-')
            && let Ok(pid) = pid_str.parse::<u32>()
            && PathBuf::from(format!("/proc/{pid}")).exists()
        {
            return None;
        }
    }
    Some(base)
}

fn launch(mode: &str) -> io::Result<(Command, tempfile::TempDir)> {
    let mut command = helper()?;
    // Keep Chromium's profile, logs and desktop caches disposable even if it
    // aborts. The singleton socket needs a short path on Linux.
    let home = tempfile::Builder::new()
        .prefix("omasium-")
        .tempdir_in("/tmp")?;
    let root = home.path();
    command
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("LANGUAGE", "en_US")
        .env_remove("DISPLAY")
        .args([
            mode,
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-sync",
            "--no-first-run",
            "--enable-features=OverlayScrollbar",
        ]);
    if env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty()) {
        omasium::apply_wayland_cef_gpu_env(&mut command);
        command.args([
            "--ozone-platform=wayland",
            // Windowless CEF has no native Wayland surface (GetNativeView() is
            // null). When WaylandFractionalScaleV1 enables per-window scaling,
            // Chromium's RenderWidgetHostViewBase::UpdateScreenInfo overwrites
            // CefRenderHandler::GetScreenInfo().device_scale_factor with 1.0.
            // GPUI owns the Wayland window and supplies output scale explicitly.
            "--disable-features=WaylandFractionalScaleV1",
        ]);
    } else {
        command.args(["--ozone-platform=headless", "--disable-gpu"]);
    }
    Ok((command, home))
}

pub fn check(fixture: bool) -> io::Result<()> {
    let (mut command, home) = launch(if fixture { "--fixture" } else { "--probe" })?;
    let status = command.status()?;
    if !status.success() {
        return Err(io::Error::other(format!("CEF check failed ({status})")));
    }
    home.close()
}

pub fn run_frame_case(request: &FrameCaseRequest) -> io::Result<(CefObservation, Option<String>)> {
    let started = Instant::now();
    let (mut command, home) = launch("--frames")?;
    let stdout_path = home.path().join("stdout.log");
    let stderr_path = home.path().join("stderr.log");
    let stdout_file = File::create(&stdout_path)?;
    let stderr_file = File::create(&stderr_path)?;

    let (socket, peer) = UnixStream::pair()?;
    let outer_timeout = Duration::from_millis(request.deadline_ms.saturating_add(5_000));
    socket.set_read_timeout(Some(outer_timeout))?;
    send(&socket, request)?;

    let mut child = command
        .stdin(Stdio::from(OwnedFd::from(peer)))
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()?;

    let received = receive::<CefObservation>(&socket);
    let _ = socket.shutdown(Shutdown::Both);

    let wait_deadline = Instant::now() + Duration::from_secs(4);
    let exit_status = loop {
        match child.try_wait()? {
            Some(status) => break Some(status),
            None if Instant::now() < wait_deadline => thread::sleep(Duration::from_millis(10)),
            None => {
                let _ = child.kill();
                break child.wait().ok();
            }
        }
    };

    let engine_banner = fs::read_to_string(&stdout_path)
        .ok()
        .and_then(|s| s.lines().next().map(str::trim).map(str::to_owned))
        .filter(|s| s.starts_with("Chromium "));

    let clean_shutdown = exit_status.is_some_and(|s| s.success());
    let mut observation = match received {
        Ok(mut obs) => {
            obs.clean_shutdown = clean_shutdown;
            obs
        }
        Err(err) => {
            let timed_out = matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            );
            let exit_note = exit_status
                .map(|s| format!("helper exited with {s}"))
                .unwrap_or_else(|| "helper timed out before exiting".to_owned());
            CefObservation {
                actual_callback: ObservedCallback::None,
                software_paint_count: 0,
                accelerated_paint_count: 0,
                popup_paint_count: 0,
                screen_info_queries: 0,
                screen_info_scale_returned: None,
                page: None,
                frame: None,
                wall_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                timed_out,
                clean_shutdown: false,
                error: Some(format!("{exit_note} ({err})")),
            }
        }
    };
    if !clean_shutdown && observation.error.is_none() && !observation.timed_out {
        let note = exit_status
            .map(|s| format!("helper exited with {s}"))
            .unwrap_or_else(|| "helper did not exit cleanly".to_owned());
        observation.error = Some(note);
    }

    let _ = home.close();
    Ok((observation, engine_banner))
}

/// How long a command may wait for a helper that doesn't read.
const HELPER_STALL: Duration = Duration::from_secs(5);

/// Cloneable sender to the single shared multi-tab `omasium-cef` helper process.
#[derive(Clone)]
pub struct HostSender(Arc<Mutex<UnixStream>>);

impl HostSender {
    pub fn send(&self, command: &HostCommand) {
        let socket = self.0.lock().unwrap();
        if send(&*socket, command).is_err() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    pub fn send_view(&self, view_id: u64, control: Control) {
        self.send(&HostCommand::ViewControl { view_id, control });
    }
}

/// The threads that see closed helpers off and then remove their temporary profiles.
static REAPERS: Mutex<Vec<thread::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Chromium's own processes may outlive the helper for a moment and still write here, which makes
/// removing it fail halfway.
fn remove_profile(profile: tempfile::TempDir) {
    let path = profile.keep();
    for _ in 0..40 {
        match std::fs::remove_dir_all(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                thread::sleep(Duration::from_millis(50));
            }
            _ => return,
        }
    }
    eprintln!("omasium: could not remove {}", path.display());
}

/// Waits, up to a few seconds, until every closed helper is gone. Goes last in `main`: a process
/// that ends first leaves its helper's files behind.
pub fn finish() {
    let reapers = std::mem::take(&mut *REAPERS.lock().unwrap_or_else(|e| e.into_inner()));
    for reaper in reapers {
        let _ = reaper.join();
    }
}

/// Single shared `omasium-cef` helper process hosting multiple live browser views.
pub struct HostSession {
    socket: Arc<Mutex<UnixStream>>,
    frame_channel: Option<FrameChannel>,
    child: Option<Child>,
    _profile: Option<tempfile::TempDir>,
}

pub struct HostChannels {
    pub control: HostControlReceiver,
    pub frames: Option<async_channel::Receiver<ProducerMessage>>,
}

struct HostControlQueueState {
    events: VecDeque<HostMessage>,
    latest_paints: HashMap<u64, HostMessage>,
    closed: bool,
}

/// Event-driven receiver that preserves every control/lifecycle event across all
/// tabs in strict FIFO order while coalescing full-window software `Update::Paint`
/// buffers to at most one unread frame per `view_id`.
pub struct HostControlReceiver {
    state: Arc<Mutex<HostControlQueueState>>,
    wake_rx: async_channel::Receiver<()>,
}

impl HostControlReceiver {
    pub async fn recv_batch(&self) -> Option<Vec<HostMessage>> {
        loop {
            let batch = self.drain_now();
            if !batch.is_empty() {
                return Some(batch);
            }
            if self.state.lock().unwrap().closed {
                return None;
            }
            if self.wake_rx.recv().await.is_err() {
                let batch = self.drain_now();
                return (!batch.is_empty()).then_some(batch);
            }
        }
    }

    fn drain_now(&self) -> Vec<HostMessage> {
        let mut guard = self.state.lock().unwrap();
        let mut out = Vec::with_capacity(guard.events.len() + guard.latest_paints.len());
        while let Some(msg) = guard.events.pop_front() {
            out.push(msg);
        }
        for (_, paint) in guard.latest_paints.drain() {
            out.push(paint);
        }
        out
    }
}

pub struct HostMessage {
    pub packet: HelperPacket,
    pub pixels: Vec<u8>,
}

fn read_host_message(input: &mut impl Read) -> io::Result<HostMessage> {
    let packet: HelperPacket = receive(&mut *input)?;
    let mut pixels = Vec::new();
    if let HelperPacket::Core(HelperMessage::ViewEvent {
        event:
            Event {
                kind: Update::Paint { width, height, .. } | Update::PopupPaint { width, height, .. },
                ..
            },
        ..
    }) = packet
    {
        pixels.resize(pixel_bytes(width, height)?, 0);
        input.read_exact(&mut pixels)?;
    }
    Ok(HostMessage { packet, pixels })
}

impl HostSession {
    pub fn start(
        mode: RenderMode,
        target_fps: u32,
        initial_dark: bool,
        initial_bg_rgb: u32,
        capabilities: Option<ConsumerCapabilities>,
        extension_launch_plan: Option<&omasium_extensions::CefExtensionLaunchPlan>,
        read_chromium_native_hosts: bool,
    ) -> io::Result<(Self, HostChannels, usize)> {
        let (mut command, home) = launch("--live")?;
        let mut projected_native_hosts = 0usize;
        if let Some(root_cache) = persistent_cef_root_cache_dir() {
            let _ = fs::create_dir_all(&root_cache);
            let sources = omasium_extensions::NativeMessagingSources::system_default(
                read_chromium_native_hosts,
            );
            if let Ok(audit) =
                omasium_extensions::project_native_messaging_hosts(&root_cache, &sources)
            {
                projected_native_hosts = audit.projected.len();
            }
            command.env(CEF_ROOT_CACHE_ENV, root_cache);
        }
        if let Some(plan) = extension_launch_plan {
            command.args(plan.cli_args());
        }
        command
            .env(MULTI_TAB_ENV, "1")
            .env(EXTENDED_EVENTS_ENV, "1")
            .env(INITIAL_DARK_MODE_ENV, if initial_dark { "1" } else { "0" })
            .env(
                INITIAL_BG_RGB_ENV,
                format!("{:06x}", initial_bg_rgb & 0x00FF_FFFF),
            )
            .env(
                FRAME_RATE_ENV,
                target_fps.clamp(1, MAX_FRAME_RATE).to_string(),
            );
        let (socket, peer) = UnixStream::pair()?;
        // A helper that stopped reading must not hold up the window, least of all while it closes.
        // `HostSender` hangs up on it instead.
        socket.set_write_timeout(Some(HELPER_STALL))?;
        let mut reader = BufReader::new(socket.try_clone()?);

        let (frame_channel, frame_rx, _child_frame_fd) = if mode == RenderMode::Accelerated {
            let (host_frame, child_frame) = FrameChannel::pair()?;
            let child_inheritable = child_frame.dup_inheritable()?;
            command
                .env(
                    FRAME_SOCKET_FD_ENV,
                    child_inheritable.as_raw_fd().to_string(),
                )
                .env(FRAME_SESSION_ID_ENV, SessionId(0).0.to_string());
            if let Some(caps) = capabilities {
                host_frame.send_consumer(&ConsumerMessage::Capabilities(caps))?;
            }
            let frame_reader = host_frame.try_clone()?;
            let (ftx, frx) = async_channel::bounded(32);
            thread::Builder::new()
                .name("omasium-frame".into())
                .spawn(move || {
                    while let Ok(message) = frame_reader.recv_producer() {
                        if ftx.send_blocking(message).is_err() {
                            break;
                        }
                    }
                })?;
            (Some(host_frame), Some(frx), Some(child_inheritable))
        } else {
            command
                .env_remove(FRAME_SOCKET_FD_ENV)
                .env_remove(FRAME_SESSION_ID_ENV);
            (None, None, None)
        };

        let child = command.stdin(Stdio::from(OwnedFd::from(peer))).spawn()?;
        drop(_child_frame_fd);
        let session = Self {
            socket: Arc::new(Mutex::new(socket)),
            frame_channel,
            child: Some(child),
            _profile: Some(home),
        };

        let queue_state = Arc::new(Mutex::new(HostControlQueueState {
            events: VecDeque::new(),
            latest_paints: HashMap::new(),
            closed: false,
        }));
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        let writer_state = Arc::clone(&queue_state);
        thread::Builder::new()
            .name("omasium-paint".into())
            .spawn(move || {
                while let Ok(host_msg) = read_host_message(&mut reader) {
                    {
                        let mut guard = writer_state.lock().unwrap();
                        match &host_msg.packet {
                            HelperPacket::Core(HelperMessage::ViewEvent { view_id, event })
                                if matches!(event.kind, Update::Paint { .. }) =>
                            {
                                guard.latest_paints.insert(*view_id, host_msg);
                            }
                            HelperPacket::Core(HelperMessage::ViewEvent { view_id, event })
                                if matches!(
                                    event.kind,
                                    Update::Committed(_)
                                        | Update::Failed(_)
                                        | Update::RendererExited(_)
                                ) =>
                            {
                                guard.latest_paints.remove(view_id);
                                guard.events.push_back(host_msg);
                            }
                            HelperPacket::Core(HelperMessage::ViewClosed { view_id }) => {
                                guard.latest_paints.remove(view_id);
                                guard.events.push_back(host_msg);
                            }
                            HelperPacket::Core(_) | HelperPacket::Extended(_) => {
                                guard.events.push_back(host_msg);
                            }
                        }
                    }
                    let _ = wake_tx.try_send(());
                }
                writer_state.lock().unwrap().closed = true;
                let _ = wake_tx.try_send(());
            })?;

        Ok((
            session,
            HostChannels {
                control: HostControlReceiver {
                    state: queue_state,
                    wake_rx,
                },
                frames: frame_rx,
            },
            projected_native_hosts,
        ))
    }

    pub fn sender(&self) -> HostSender {
        HostSender(self.socket.clone())
    }

    pub fn send(&self, command: &HostCommand) {
        self.sender().send(command);
    }

    pub fn send_frame_control(&self, message: &ConsumerMessage) {
        if let Some(channel) = &self.frame_channel
            && channel.send_consumer(message).is_err()
        {
            channel.shutdown();
        }
    }
}

impl Drop for HostSession {
    fn drop(&mut self) {
        if let Ok(socket) = self.socket.lock() {
            let _ = send(&*socket, &HostCommand::Shutdown);
        }
        if let Some(channel) = &self.frame_channel {
            channel.shutdown();
        }
        if let Ok(socket) = self.socket.lock() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let Some(mut child) = self.child.take() else {
            return;
        };
        let profile = self._profile.take();
        // Reap the CEF helper asynchronously so switching render modes or closing a window
        // never blocks the UI thread for up to 4 seconds while Chromium flushes/exits.
        let reaper = thread::Builder::new()
            .name("omasium-cef-reaper".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(4);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(15));
                        }
                        _ => {
                            eprintln!("omasium: engine failed to shut down in time");
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                    }
                }
                if let Some(profile) = profile {
                    remove_profile(profile);
                }
            });
        if let Ok(reaper) = reaper {
            let mut reapers = REAPERS.lock().unwrap_or_else(|e| e.into_inner());
            reapers.retain(|earlier| !earlier.is_finished());
            reapers.push(reaper);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium::ScaleMode;

    #[test]
    fn a_helper_that_stops_reading_is_hung_up_on() {
        let (socket, _stalled) = UnixStream::pair().unwrap();
        socket
            .set_write_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let sender = HostSender(Arc::new(Mutex::new(socket)));
        let started = Instant::now();
        for view_id in 0..50_000 {
            sender.send(&HostCommand::SetHidden {
                view_id,
                hidden: true,
            });
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        let socket = sender.0.lock().unwrap();
        assert!(send(&*socket, &HostCommand::Shutdown).is_err());
    }

    #[test]
    fn truncated_host_frame_never_reaches_the_window() {
        let mut buf = vec![];
        let msg = HelperMessage::ViewEvent {
            view_id: 7,
            event: Event {
                document: 1,
                kind: Update::Paint {
                    layout_revision: 1,
                    logical_width: 1,
                    logical_height: 1,
                    scale: 1.,
                    scale_mode: ScaleMode::Exact,
                    width: 1,
                    height: 1,
                },
            },
        };
        send(&mut buf, &msg).unwrap();
        buf.extend([1, 2, 3]);
        assert!(read_host_message(&mut buf.as_slice()).is_err());
        buf.push(4);
        let decoded = read_host_message(&mut buf.as_slice()).unwrap();
        assert_eq!(decoded.pixels, [1, 2, 3, 4]);
    }

    #[test]
    fn popup_paint_reads_exact_pixel_payload() {
        let mut buf = vec![];
        let msg = HelperMessage::ViewEvent {
            view_id: 2,
            event: Event {
                document: 2,
                kind: Update::PopupPaint {
                    popup_id: 3,
                    rect: omasium::geometry::LogicalRect::new(10, 20, 2, 1),
                    width: 2,
                    height: 1,
                },
            },
        };
        send(&mut buf, &msg).unwrap();
        buf.extend([1, 2, 3, 4, 5, 6, 7]);
        assert!(read_host_message(&mut buf.as_slice()).is_err());
        buf.push(8);
        let decoded = read_host_message(&mut buf.as_slice()).unwrap();
        assert_eq!(decoded.pixels, [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn read_host_message_decodes_both_core_and_extended_packets_in_order() {
        use crate::shell::host_protocol::{HelperExtensionEvent, ShieldMode};

        let mut buf = Vec::new();
        send(&mut buf, &HelperMessage::ViewCreated { view_id: 3 }).unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::ShieldStatsUpdated {
                view_id: 3,
                host: "example.com".into(),
                mode: ShieldMode::Off,
                blocked_count: 0,
                show_lowered_indicator: true,
            },
        )
        .unwrap();
        send(
            &mut buf,
            &HelperExtensionEvent::AudioStateChanged {
                view_id: 3,
                audible: true,
                muted: false,
                has_video_access: false,
                has_audio_access: false,
            },
        )
        .unwrap();

        let mut slice = buf.as_slice();
        let first = read_host_message(&mut slice).unwrap();
        assert!(matches!(
            first.packet,
            HelperPacket::Core(HelperMessage::ViewCreated { view_id: 3 })
        ));
        assert!(first.pixels.is_empty());

        let second = read_host_message(&mut slice).unwrap();
        assert!(matches!(
            second.packet,
            HelperPacket::Extended(HelperExtensionEvent::ShieldStatsUpdated {
                view_id: 3,
                show_lowered_indicator: true,
                ..
            })
        ));

        let third = read_host_message(&mut slice).unwrap();
        assert!(matches!(
            third.packet,
            HelperPacket::Extended(HelperExtensionEvent::AudioStateChanged {
                view_id: 3,
                audible: true,
                muted: false,
                ..
            })
        ));
    }
}
