//! The GPUI process can still start if the optional CEF package fails to load.
use omasium::{Control, Event, Route, Update, Viewport, pixel_bytes, receive, send};
use std::io::{BufReader, Read};
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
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
        command.arg("--ozone-platform=wayland");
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

pub struct Session {
    socket: UnixStream,
    child: Child,
    _profile: tempfile::TempDir,
}

pub struct Message {
    pub event: Event,
    pub pixels: Vec<u8>,
}

fn read_message(input: &mut impl Read) -> io::Result<Message> {
    let event: Event = receive(&mut *input)?;
    let mut pixels = vec![];
    if let Update::Paint { width, height, .. } = event.kind {
        pixels.resize(pixel_bytes(width, height)?, 0);
        input.read_exact(&mut pixels)?;
    }
    Ok(Message { event, pixels })
}

impl Session {
    pub fn start(
        route: Route,
        viewport: Viewport,
    ) -> io::Result<(Self, async_channel::Receiver<Message>)> {
        let (mut command, home) = launch("--live")?;
        let (socket, peer) = UnixStream::pair()?;
        let mut reader = BufReader::new(socket.try_clone()?);
        send(&socket, &(route, viewport))?;
        let child = command.stdin(Stdio::from(OwnedFd::from(peer))).spawn()?;
        let session = Self {
            socket,
            child,
            _profile: home,
        };
        // At most one unread frame. Backpressure must not build a queue of
        // full-window allocations while GPUI is busy or closing.
        let (tx, rx) = async_channel::bounded(1);
        thread::Builder::new()
            .name("omasium-paint".into())
            .spawn(move || {
                while let Ok(message) = read_message(&mut reader) {
                    if tx.send_blocking(message).is_err() {
                        break;
                    }
                }
            })?;
        Ok((session, rx))
    }

    pub fn send(&self, command: &Control) {
        if send(&self.socket, command).is_err() {
            let _ = self.socket.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // EOF asks the helper to close on its UI thread, even mid-navigation.
        // Interrupt a pending frame write before waiting for that thread.
        let _ = self.socket.shutdown(Shutdown::Both);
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

    #[test]
    fn truncated_frame_never_reaches_the_window() {
        let mut buf = vec![];
        let event = Event {
            document: 1,
            kind: Update::Paint {
                viewport: Viewport {
                    width: 1,
                    height: 1,
                    scale: 1.,
                },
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
}
