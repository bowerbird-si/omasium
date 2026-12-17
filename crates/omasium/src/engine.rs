//! The GPUI process can still start if the optional CEF package fails to load.
use omasium::diagnostics::{CefObservation, FrameCaseRequest, ObservedCallback};
use omasium::frame_channel::FrameChannel;
use omasium::frame_protocol::{ConsumerCapabilities, ConsumerMessage, ProducerMessage, SessionId};
use omasium::{
    Control, Event, FRAME_RATE_ENV, FRAME_SESSION_ID_ENV, FRAME_SOCKET_FD_ENV, MAX_FRAME_RATE,
    PageLayout, RenderMode, Route, Update, pixel_bytes, receive, send,
};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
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
        ]);
    if env::var_os("WAYLAND_DISPLAY").is_some_and(|s| !s.is_empty()) {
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

#[derive(Clone)]
pub struct SessionSender(Arc<Mutex<UnixStream>>);

impl SessionSender {
    pub fn send(&self, command: &Control) {
        let socket = self.0.lock().unwrap();
        if send(&*socket, command).is_err() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

pub struct Session {
    socket: Arc<Mutex<UnixStream>>,
    frame_channel: Option<FrameChannel>,
    child: Child,
    _profile: tempfile::TempDir,
}

pub struct SessionChannels {
    pub control: ControlReceiver,
    pub frames: Option<async_channel::Receiver<ProducerMessage>>,
}

struct ControlQueueState {
    events: VecDeque<Message>,
    latest_paint: Option<Message>,
    closed: bool,
}

/// Event-driven receiver that preserves every control/lifecycle event in order
/// while coalescing full-window software `Update::Paint` buffers to at most one
/// unread frame. Prevents slow software uploads from stalling CEF's UI thread.
pub struct ControlReceiver {
    state: Arc<Mutex<ControlQueueState>>,
    wake_rx: async_channel::Receiver<()>,
}

impl ControlReceiver {
    pub async fn recv_batch(&self) -> Option<Vec<Message>> {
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

    fn drain_now(&self) -> Vec<Message> {
        let mut guard = self.state.lock().unwrap();
        let mut out =
            Vec::with_capacity(guard.events.len() + usize::from(guard.latest_paint.is_some()));
        while let Some(msg) = guard.events.pop_front() {
            out.push(msg);
        }
        if let Some(paint) = guard.latest_paint.take() {
            out.push(paint);
        }
        out
    }
}

pub struct Message {
    pub event: Event,
    pub pixels: Vec<u8>,
}

fn read_message(input: &mut impl Read) -> io::Result<Message> {
    let event: Event = receive(&mut *input)?;
    let mut pixels = vec![];
    if let Update::Paint { width, height, .. } | Update::PopupPaint { width, height, .. } =
        event.kind
    {
        pixels.resize(pixel_bytes(width, height)?, 0);
        input.read_exact(&mut pixels)?;
    }
    Ok(Message { event, pixels })
}

impl Session {
    pub fn start(
        route: Route,
        layout: PageLayout,
        mode: RenderMode,
        session_id: SessionId,
        target_fps: u32,
        capabilities: Option<ConsumerCapabilities>,
    ) -> io::Result<(Self, SessionChannels)> {
        let (mut command, home) = launch("--live")?;
        command.env(
            FRAME_RATE_ENV,
            target_fps.clamp(1, MAX_FRAME_RATE).to_string(),
        );
        let (socket, peer) = UnixStream::pair()?;
        let mut reader = BufReader::new(socket.try_clone()?);
        send(&socket, &(route, layout))?;

        let (frame_channel, frame_rx, _child_frame_fd) = if mode == RenderMode::Accelerated {
            let (host_frame, child_frame) = FrameChannel::pair()?;
            let child_inheritable = child_frame.dup_inheritable()?;
            command
                .env(
                    FRAME_SOCKET_FD_ENV,
                    child_inheritable.as_raw_fd().to_string(),
                )
                .env(FRAME_SESSION_ID_ENV, session_id.0.to_string());
            if let Some(caps) = capabilities {
                host_frame.send_consumer(&ConsumerMessage::Capabilities(caps))?;
            }
            let frame_reader = host_frame.try_clone()?;
            let (ftx, frx) = async_channel::bounded(8);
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
            child,
            _profile: home,
        };
        // Retain at most one unread full-window software paint while queuing
        // non-paint lifecycle/input events without stalling CEF's UI thread.
        let queue_state = Arc::new(Mutex::new(ControlQueueState {
            events: VecDeque::new(),
            latest_paint: None,
            closed: false,
        }));
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        let writer_state = Arc::clone(&queue_state);
        thread::Builder::new()
            .name("omasium-paint".into())
            .spawn(move || {
                while let Ok(message) = read_message(&mut reader) {
                    {
                        let mut guard = writer_state.lock().unwrap();
                        if matches!(message.event.kind, Update::Paint { .. }) {
                            guard.latest_paint = Some(message);
                        } else {
                            if matches!(
                                message.event.kind,
                                Update::Committed(_)
                                    | Update::Failed(_)
                                    | Update::RendererExited(_)
                            ) {
                                guard.latest_paint = None;
                            }
                            guard.events.push_back(message);
                        }
                    }
                    let _ = wake_tx.try_send(());
                }
                writer_state.lock().unwrap().closed = true;
                let _ = wake_tx.try_send(());
            })?;
        Ok((
            session,
            SessionChannels {
                control: ControlReceiver {
                    state: queue_state,
                    wake_rx,
                },
                frames: frame_rx,
            },
        ))
    }

    pub fn sender(&self) -> SessionSender {
        SessionSender(self.socket.clone())
    }

    pub fn send(&self, command: &Control) {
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

impl Drop for Session {
    fn drop(&mut self) {
        // EOF asks the helper to close on its UI thread, even mid-navigation.
        // Interrupt any pending control or frame writes before waiting.
        if let Some(channel) = &self.frame_channel {
            channel.shutdown();
        }
        if let Ok(socket) = self.socket.lock() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => {
                    eprintln!("omasium: engine failed to shut down in time");
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omasium::ScaleMode;

    #[test]
    fn truncated_frame_never_reaches_the_window() {
        let mut buf = vec![];
        let event = Event {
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
        };
        send(&mut buf, &event).unwrap();
        buf.extend([1, 2, 3]);
        assert!(read_message(&mut buf.as_slice()).is_err());
        buf.push(4);
        assert_eq!(
            read_message(&mut buf.as_slice()).unwrap().pixels,
            [1, 2, 3, 4]
        );
    }

    #[test]
    fn popup_paint_reads_exact_pixel_payload() {
        let mut buf = vec![];
        let event = Event {
            document: 2,
            kind: Update::PopupPaint {
                popup_id: 3,
                rect: omasium::geometry::LogicalRect::new(10, 20, 2, 1),
                width: 2,
                height: 1,
            },
        };
        send(&mut buf, &event).unwrap();
        buf.extend([1, 2, 3, 4, 5, 6, 7]);
        assert!(read_message(&mut buf.as_slice()).is_err());
        buf.push(8);
        let msg = read_message(&mut buf.as_slice()).unwrap();
        assert_eq!(msg.pixels, [1, 2, 3, 4, 5, 6, 7, 8]);
    }
}
