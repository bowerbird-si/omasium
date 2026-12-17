//! Embedded Omarchy default agent terminal tab (`Ctrl+Alt+A`, `docs/right-panel.md` §2.5).
//!
//! Design invariants:
//! - **Zero custom LLM chat UI, zero API keys, zero 3-way scope switcher.**
//! - **Lazy-spawned (0 MiB RAM until opened):** no PTY or child process starts until the
//!   user explicitly opens the `Agent` tab or presses `Ctrl+Alt+A`.
//! - Launches Omarchy's configured default agent (`omarchy agent --inline` reading
//!   `~/.config/omarchy/defaults/agent` via `omarchy-default-agent`).
//! - Injects the single unified scope (`OMASIUM_SOCKET`, `OMASIUM_SESSION_TOKEN`,
//!   `OMASIUM_TAB_ID`, `OMASIUM_WORKSPACE`, `OMASIUM_PROJECT_DIR`) with `cwd` in the
//!   workspace's linked project folder (falling back to `agent.fallback_dir`, e.g. `~/Work`).
//! - Shows a clean `Choose default agent` fallback (`omarchy-shell omarchy.agents open`)
//!   when no default agent is configured or the command is unavailable.
//! - Supports `Pop out ↗` handoff to a Hyprland-tiled terminal (`--continue`).

use std::env;
use std::ffi::CStr;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use gpui::{
    AnyElement, Context, FocusHandle, FontWeight, KeyDownEvent, Role, div, prelude::*, px, rgb,
};
use omasium_config::AgentConfig;
use omasium_notes::expand_notes_dir;

use crate::{Shell, Theme};

const MAX_SCROLLBACK_LINES: usize = 400;

/// Unified launch scope injected into `omarchy agent --inline` (`docs/right-panel.md` §2.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentLaunchContext {
    pub socket_path: PathBuf,
    pub session_token: Option<String>,
    pub tab_id: String,
    pub workspace: String,
    pub project_dir: PathBuf,
    pub is_private: bool,
}

impl AgentLaunchContext {
    /// Build unified scope env vars (`OMASIUM_SOCKET`, `OMASIUM_SESSION_TOKEN`,
    /// `OMASIUM_TAB_ID`, `OMASIUM_WORKSPACE`, `OMASIUM_PROJECT_DIR`).
    ///
    /// Per `docs/right-panel.md` §2.5, Private windows suspend `OMASIUM_SESSION_TOKEN`.
    #[must_use]
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        let mut pairs = vec![
            (
                "OMASIUM_SOCKET".to_owned(),
                self.socket_path.display().to_string(),
            ),
            ("OMASIUM_TAB_ID".to_owned(), self.tab_id.clone()),
            ("OMASIUM_WORKSPACE".to_owned(), self.workspace.clone()),
            (
                "OMASIUM_PROJECT_DIR".to_owned(),
                self.project_dir.display().to_string(),
            ),
            ("TERM".to_owned(), "xterm-256color".to_owned()),
            ("COLORTERM".to_owned(), "truecolor".to_owned()),
        ];
        if !self.is_private
            && let Some(ref token) = self.session_token
            && !token.is_empty()
        {
            pairs.push(("OMASIUM_SESSION_TOKEN".to_owned(), token.clone()));
        }
        pairs
    }
}

/// Resolve the default local broker socket path (`$XDG_RUNTIME_DIR/omasium/broker.sock`).
#[must_use]
pub fn default_omasium_socket_path() -> PathBuf {
    if let Some(runtime) = env::var_os("XDG_RUNTIME_DIR")
        && !runtime.is_empty()
    {
        return PathBuf::from(runtime).join("omasium/broker.sock");
    }
    PathBuf::from("/tmp/omasium-broker.sock")
}

/// Resolve the effective `cwd` (`OMASIUM_PROJECT_DIR`) from an optional linked project
/// directory and `agent.fallback_dir`, falling back cleanly to `$HOME` or `/tmp`.
#[must_use]
pub fn resolve_agent_project_dir(linked_repo: Option<&str>, fallback_dir: &str) -> PathBuf {
    if let Some(repo) = linked_repo
        && !repo.trim().is_empty()
    {
        let candidate = expand_notes_dir(repo);
        if candidate.is_dir() {
            return candidate;
        }
    }
    let fallback = expand_notes_dir(fallback_dir);
    if fallback.is_dir() {
        return fallback;
    }
    if let Some(home) = env::home_dir()
        && home.is_dir()
    {
        return home;
    }
    env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
}

/// Read Omarchy's configured default coding agent from `~/.config/omarchy/defaults/agent`
/// (matching `/usr/share/omarchy/bin/omarchy-default-agent`).
#[must_use]
pub fn detect_omarchy_default_agent() -> Option<String> {
    let path = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|h| h.join(".config")))
        .map(|cfg| cfg.join("omarchy/defaults/agent"))?;
    read_default_agent_file(&path)
}

#[must_use]
pub fn read_default_agent_file(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    let agent = content.lines().next()?.trim();
    (!agent.is_empty()).then(|| agent.to_owned())
}

/// Check if an executable name (or absolute path) exists on `$PATH`.
#[must_use]
pub fn command_exists_on_path(program: &str) -> bool {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return false;
    }
    let direct = Path::new(trimmed);
    if direct.components().count() > 1 {
        return direct.is_file();
    }
    let Some(path_var) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path_var).any(|dir| dir.join(trimmed).is_file())
}

/// Parse a configured agent command string (e.g. `"omarchy agent --inline"`) into
/// `(program, args)`.
#[must_use]
pub fn parse_agent_command(cmd: &str) -> Option<(String, Vec<String>)> {
    let mut parts = cmd.split_whitespace();
    let program = parts.next()?.to_owned();
    let args = parts.map(str::to_owned).collect();
    Some((program, args))
}

/// Minimal ANSI/VT100 line buffer backing the embedded GPUI coding-agent terminal.
#[derive(Clone, Debug, Default)]
pub struct TerminalBuffer {
    lines: Vec<String>,
    cursor_col: usize,
    parser: AnsiState,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AnsiState {
    #[default]
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

impl TerminalBuffer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            cursor_col: 0,
            parser: AnsiState::Normal,
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.lines.push(String::new());
        self.cursor_col = 0;
        self.parser = AnsiState::Normal;
    }

    /// Feed raw UTF-8/byte stream chunks from the PTY master fd, stripping ANSI/CSI/OSC
    /// escape sequences cleanly while handling `\r`, `\n`, `\x08`, and screen clears.
    pub fn push_bytes(&mut self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        let mut csi_buf = String::new();
        for ch in text.chars() {
            match self.parser {
                AnsiState::Normal => match ch {
                    '\x1b' => self.parser = AnsiState::Esc,
                    '\n' => {
                        self.lines.push(String::new());
                        self.cursor_col = 0;
                        if self.lines.len() > MAX_SCROLLBACK_LINES {
                            let excess = self.lines.len() - MAX_SCROLLBACK_LINES;
                            self.lines.drain(0..excess);
                        }
                    }
                    '\r' => {
                        self.cursor_col = 0;
                    }
                    '\x08' => {
                        if self.cursor_col > 0 {
                            self.cursor_col -= 1;
                            if let Some(last) = self.lines.last_mut() {
                                truncate_to_char_col(last, self.cursor_col);
                            }
                        }
                    }
                    '\t' => {
                        let spaces = 4 - (self.cursor_col % 4);
                        for _ in 0..spaces {
                            self.write_char(' ');
                        }
                    }
                    c if !c.is_control() => self.write_char(c),
                    _ => {}
                },
                AnsiState::Esc => match ch {
                    '[' => {
                        csi_buf.clear();
                        self.parser = AnsiState::Csi;
                    }
                    ']' => self.parser = AnsiState::Osc,
                    _ => self.parser = AnsiState::Normal,
                },
                AnsiState::Csi => {
                    if ('@'..='~').contains(&ch) {
                        if ch == 'J' && (csi_buf == "2" || csi_buf == "3") {
                            self.clear();
                        } else if ch == 'K'
                            && let Some(last) = self.lines.last_mut()
                        {
                            truncate_to_char_col(last, self.cursor_col);
                        }
                        csi_buf.clear();
                        self.parser = AnsiState::Normal;
                    } else {
                        csi_buf.push(ch);
                    }
                }
                AnsiState::Osc => match ch {
                    '\x07' => self.parser = AnsiState::Normal,
                    '\x1b' => self.parser = AnsiState::OscEsc,
                    _ => {}
                },
                AnsiState::OscEsc => {
                    self.parser = AnsiState::Normal;
                }
            }
        }
    }

    fn write_char(&mut self, ch: char) {
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        let line = self.lines.last_mut().expect("non-empty");
        let char_count = line.chars().count();
        if self.cursor_col >= char_count {
            line.push(ch);
        } else {
            let mut chars: Vec<char> = line.chars().collect();
            chars[self.cursor_col] = ch;
            *line = chars.into_iter().collect();
        }
        self.cursor_col += 1;
    }

    #[must_use]
    pub fn lines(&self) -> &[String] {
        &self.lines
    }
}

fn truncate_to_char_col(s: &mut String, col: usize) {
    if let Some((byte_idx, _)) = s.char_indices().nth(col) {
        s.truncate(byte_idx);
    }
}

/// Convert a GPUI `KeyDownEvent` into raw VT100 terminal bytes for the PTY master.
#[must_use]
pub fn key_event_to_pty_bytes(event: &KeyDownEvent) -> Option<Vec<u8>> {
    let ks = &event.keystroke;
    if ks.modifiers.alt || ks.modifiers.platform {
        return None;
    }
    if ks.modifiers.control && !ks.modifiers.shift {
        let key = ks.key.to_ascii_lowercase();
        if key.len() == 1 {
            let b = key.as_bytes()[0];
            if b.is_ascii_lowercase() {
                return Some(vec![b - b'a' + 1]);
            }
        }
        return None;
    }
    match ks.key.as_str() {
        "enter" => Some(b"\r".to_vec()),
        "backspace" => Some(vec![0x7f]),
        "tab" => Some(b"\t".to_vec()),
        "up" => Some(b"\x1b[A".to_vec()),
        "down" => Some(b"\x1b[B".to_vec()),
        "right" => Some(b"\x1b[C".to_vec()),
        "left" => Some(b"\x1b[D".to_vec()),
        "home" => Some(b"\x1b[H".to_vec()),
        "end" => Some(b"\x1b[F".to_vec()),
        "delete" => Some(b"\x1b[3~".to_vec()),
        _ => ks
            .key_char
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| s.as_bytes().to_vec()),
    }
}

/// Live POSIX PTY session hosting `omarchy agent --inline`.
struct PtySession {
    master_fd: OwnedFd,
    child: Child,
    cols: u16,
    rows: u16,
}

impl PtySession {
    fn spawn(
        program: &str,
        args: &[String],
        ctx: &AgentLaunchContext,
        cols: u16,
        rows: u16,
        buffer: Arc<Mutex<TerminalBuffer>>,
        wake_tx: async_channel::Sender<()>,
    ) -> Result<Self, String> {
        let (master_fd, slave_fd) = open_posix_pty(cols, rows)?;
        let slave_raw = slave_fd.as_raw_fd();

        let stdin_fd = dup_fd(slave_raw)?;
        let stdout_fd = dup_fd(slave_raw)?;
        let stderr_fd = dup_fd(slave_raw)?;

        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(&ctx.project_dir)
            .stdin(Stdio::from(stdin_fd))
            .stdout(Stdio::from(stdout_fd))
            .stderr(Stdio::from(stderr_fd));

        for (k, v) in ctx.env_pairs() {
            cmd.env(k, v);
        }
        if ctx.is_private {
            cmd.env_remove("OMASIUM_SESSION_TOKEN");
        }

        // SAFETY: `pre_exec` runs between `fork` and `exec` using async-signal-safe syscalls only.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let _ = libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn `{program}`: {err}"))?;
        drop(slave_fd);

        let reader_fd = dup_fd(master_fd.as_raw_fd())?;
        thread::Builder::new()
            .name("omasium-agent-pty".into())
            .spawn(move || {
                let mut reader = std::fs::File::from(reader_fd);
                let mut chunk = [0u8; 4096];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = buffer.lock() {
                                guard.push_bytes(&chunk[..n]);
                            }
                            let _ = wake_tx.try_send(());
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = wake_tx.try_send(());
            })
            .map_err(|err| format!("failed to start PTY reader thread: {err}"))?;

        Ok(Self {
            master_fd,
            child,
            cols,
            rows,
        })
    }

    fn write_bytes(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // SAFETY: `master_fd` is a valid owned file descriptor while `PtySession` is alive.
        let dup = match dup_fd(self.master_fd.as_raw_fd()) {
            Ok(fd) => fd,
            Err(_) => return,
        };
        let mut writer = std::fs::File::from(dup);
        let _ = writer.write_all(bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(20);
        let rows = rows.max(6);
        if self.cols == cols && self.rows == rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: valid PTY master fd and initialized `winsize`.
        unsafe {
            let _ = libc::ioctl(self.master_fd.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }
    }

    fn is_exited(&mut self) -> Option<i32> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.code().unwrap_or(-1))
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        // SAFETY: cleanly notify child process group on teardown so no orphans survive.
        unsafe {
            let _ = libc::kill(-pid, libc::SIGHUP);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn open_posix_pty(cols: u16, rows: u16) -> Result<(OwnedFd, OwnedFd), String> {
    // SAFETY: standard POSIX PTY open sequence.
    let master_raw = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if master_raw < 0 {
        return Err(format!(
            "posix_openpt failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: newly created valid fd.
    let master_fd = unsafe { OwnedFd::from_raw_fd(master_raw) };
    unsafe {
        if libc::grantpt(master_fd.as_raw_fd()) != 0 {
            return Err(format!(
                "grantpt failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        if libc::unlockpt(master_fd.as_raw_fd()) != 0 {
            return Err(format!(
                "unlockpt failed: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    let mut name_buf = [0 as libc::c_char; 256];
    // SAFETY: buffer is 256 bytes and null-terminated on success.
    let rc =
        unsafe { libc::ptsname_r(master_fd.as_raw_fd(), name_buf.as_mut_ptr(), name_buf.len()) };
    if rc != 0 {
        return Err(format!("ptsname_r failed (errno {rc})"));
    }
    // SAFETY: `ptsname_r` returned 0 so `name_buf` contains a valid C string.
    let slave_cstr = unsafe { CStr::from_ptr(name_buf.as_ptr()) };
    let slave_raw = unsafe { libc::open(slave_cstr.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if slave_raw < 0 {
        return Err(format!(
            "open slave pty failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: newly opened valid slave fd.
    let slave_fd = unsafe { OwnedFd::from_raw_fd(slave_raw) };

    let ws = libc::winsize {
        ws_row: rows.max(6),
        ws_col: cols.max(20),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        let _ = libc::ioctl(master_fd.as_raw_fd(), libc::TIOCSWINSZ, &ws);
    }

    Ok((master_fd, slave_fd))
}

fn dup_fd(raw: RawFd) -> Result<OwnedFd, String> {
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` duplicates an existing valid fd atomically with CLOEXEC.
    let fd = unsafe { libc::fcntl(raw, libc::F_DUPFD_CLOEXEC, 0) };
    if fd < 0 {
        return Err(format!(
            "fcntl(F_DUPFD_CLOEXEC) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: newly duplicated valid fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Lifecycle state of the lazy-spawned `Agent` tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    /// Never opened yet — 0 PTYs, 0 MiB overhead (`docs/right-panel.md` §2.5).
    Idle,
    /// No default Omarchy agent configured or command binary unavailable on `PATH`.
    Unavailable { reason: String },
    /// Live PTY session running `omarchy agent --inline`.
    Running {
        agent_name: String,
        pinned_tab_id: String,
        pinned_workspace: String,
        project_dir: PathBuf,
        private_suspended: bool,
    },
    /// Session exited cleanly or with a non-zero exit code; user can restart.
    Exited {
        agent_name: String,
        code: i32,
        project_dir: PathBuf,
    },
}

/// Window-level controller for the lazy `Agent` tab PTY (`docs/right-panel.md` §2.5).
pub struct AgentTabController {
    status: AgentStatus,
    pty: Option<PtySession>,
    buffer: Arc<Mutex<TerminalBuffer>>,
    last_context: Option<AgentLaunchContext>,
    _wake_task: Option<gpui::Task<()>>,
}

impl Default for AgentTabController {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentTabController {
    /// Construct an idle controller with zero spawned processes or threads.
    #[must_use]
    pub fn new() -> Self {
        Self {
            status: AgentStatus::Idle,
            pty: None,
            buffer: Arc::new(Mutex::new(TerminalBuffer::new())),
            last_context: None,
            _wake_task: None,
        }
    }

    #[must_use]
    pub fn status(&self) -> &AgentStatus {
        &self.status
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self.status, AgentStatus::Running { .. }) && self.pty.is_some()
    }

    /// Lazily start the `Agent` tab ONLY when first opened (or explicitly restarted).
    ///
    /// Never tears down or restarts an already-running session on browser tab switch!
    pub fn ensure_started(
        &mut self,
        config: &AgentConfig,
        ctx: AgentLaunchContext,
        cols: u16,
        rows: u16,
        window: &mut gpui::Window,
        cx: &mut Context<Shell>,
    ) {
        if self.is_running() {
            return;
        }
        self.start_fresh(config, ctx, cols, rows, window, cx);
    }

    /// Force-restart the agent session cleanly.
    pub fn start_fresh(
        &mut self,
        config: &AgentConfig,
        ctx: AgentLaunchContext,
        cols: u16,
        rows: u16,
        window: &mut gpui::Window,
        cx: &mut Context<Shell>,
    ) {
        self.shutdown();
        self.last_context = Some(ctx.clone());

        let Some((program, args)) = parse_agent_command(&config.command) else {
            self.status = AgentStatus::Unavailable {
                reason: "Configured agent.command is empty.".into(),
            };
            return;
        };

        let is_default_omarchy = program == "omarchy" || program == "omarchy-agent";
        let default_agent = detect_omarchy_default_agent();

        if is_default_omarchy && default_agent.is_none() {
            self.status = AgentStatus::Unavailable {
                reason:
                    "No default Omarchy coding agent selected in ~/.config/omarchy/defaults/agent."
                        .into(),
            };
            return;
        }
        if !command_exists_on_path(&program) {
            self.status = AgentStatus::Unavailable {
                reason: format!("`{program}` is not installed or not on PATH."),
            };
            return;
        }

        let agent_name = default_agent.unwrap_or_else(|| program.clone());
        let (wake_tx, wake_rx) = async_channel::bounded::<()>(1);

        if let Ok(mut buf) = self.buffer.lock() {
            buf.clear();
        }

        match PtySession::spawn(
            &program,
            &args,
            &ctx,
            cols,
            rows,
            Arc::clone(&self.buffer),
            wake_tx,
        ) {
            Ok(pty) => {
                let task = cx.spawn_in(window, async move |this, cx| {
                    while wake_rx.recv().await.is_ok() {
                        if this
                            .update(cx, |shell, cx| {
                                shell.poll_agent_status();
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                });
                self.pty = Some(pty);
                self._wake_task = Some(task);
                self.status = AgentStatus::Running {
                    agent_name,
                    pinned_tab_id: ctx.tab_id,
                    pinned_workspace: ctx.workspace,
                    project_dir: ctx.project_dir,
                    private_suspended: ctx.is_private,
                };
            }
            Err(reason) => {
                self.status = AgentStatus::Unavailable { reason };
            }
        }
    }

    pub fn poll_exit(&mut self) {
        if let Some(pty) = &mut self.pty
            && let Some(code) = pty.is_exited()
        {
            let (agent_name, project_dir) = match &self.status {
                AgentStatus::Running {
                    agent_name,
                    project_dir,
                    ..
                } => (agent_name.clone(), project_dir.clone()),
                _ => ("agent".to_owned(), PathBuf::from(".")),
            };
            self.pty = None;
            self.status = AgentStatus::Exited {
                agent_name,
                code,
                project_dir,
            };
        }
    }

    pub fn write_bytes(&self, bytes: &[u8]) {
        if let Some(pty) = &self.pty {
            pty.write_bytes(bytes);
        }
    }

    pub fn resize_for_pixels(&mut self, width_px: f32, height_px: f32, font_size: f32) {
        if let Some(pty) = &mut self.pty {
            let char_w = (font_size * 0.62).max(6.0);
            let line_h = (font_size * 1.38).max(12.0);
            let cols = ((width_px - 20.0).max(120.0) / char_w).floor() as u16;
            let rows = ((height_px - 80.0).max(120.0) / line_h).floor() as u16;
            pty.resize(cols, rows);
        }
    }

    pub fn shutdown(&mut self) {
        self._wake_task = None;
        self.pty = None;
        self.status = AgentStatus::Idle;
    }

    #[must_use]
    pub fn visible_lines(&self) -> Vec<String> {
        self.buffer
            .lock()
            .map(|b| b.lines().to_vec())
            .unwrap_or_default()
    }

    /// Launch `omarchy-shell omarchy.agents open` detached (`Choose default agent` button).
    pub fn launch_choose_default_agent() -> bool {
        Command::new("omarchy-shell")
            .args(["omarchy.agents", "open"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }

    /// Hand off the session (`--continue`) to a standalone Hyprland-tiled terminal (`Pop out ↗`).
    pub fn pop_out_session(&self, config: &AgentConfig) -> bool {
        let Some(ctx) = &self.last_context else {
            return false;
        };
        let mut cmd = if command_exists_on_path("omarchy") {
            let mut c = Command::new("omarchy");
            c.args(["agent", "--continue"]);
            c
        } else if let Some((prog, args)) = parse_agent_command(&config.command) {
            let mut c = Command::new(prog);
            c.args(args);
            c
        } else {
            return false;
        };
        cmd.current_dir(&ctx.project_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (k, v) in ctx.env_pairs() {
            cmd.env(k, v);
        }
        cmd.spawn().is_ok()
    }
}

/// Render the minimal coding-agent PTY surface inside the Right Panel `Agent` tab.
pub fn render_agent_tab(
    agent: &AgentTabController,
    agent_focus: &FocusHandle,
    theme: &Theme,
    cx: &Context<Shell>,
) -> AnyElement {
    match agent.status() {
        AgentStatus::Idle => div()
            .flex_1()
            .min_h_0()
            .p(px(14.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .child(
                div()
                    .text_color(rgb(theme.secondary))
                    .child("Starting Omarchy default agent…"),
            )
            .into_any_element(),

        AgentStatus::Unavailable { reason } => {
            let reason_text = reason.clone();
            div()
                .id("agent-unavailable")
                .flex_1()
                .min_h_0()
                .p(px(16.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.foreground))
                        .child("Omarchy Agent"),
                )
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(theme.secondary))
                        .child(reason_text),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .id("agent-choose-default")
                                .role(Role::Button)
                                .aria_label("Choose default agent")
                                .cursor_pointer()
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(5.))
                                .bg(rgb(theme.accent))
                                .text_color(rgb(theme.background))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(12.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.choose_default_agent(cx);
                                }))
                                .child("Choose default agent"),
                        )
                        .child(
                            div()
                                .id("agent-retry")
                                .role(Role::Button)
                                .aria_label("Retry agent")
                                .cursor_pointer()
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(px(5.))
                                .border_1()
                                .border_color(rgb(theme.border))
                                .text_size(px(11.5))
                                .text_color(rgb(theme.foreground))
                                .hover(|s| s.bg(rgb(theme.selection)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.restart_agent_tab(window, cx);
                                }))
                                .child("Retry"),
                        ),
                )
                .into_any_element()
        }

        AgentStatus::Running {
            agent_name,
            project_dir,
            ..
        }
        | AgentStatus::Exited {
            agent_name,
            project_dir,
            ..
        } => {
            let exited_code = match agent.status() {
                AgentStatus::Exited { code, .. } => Some(*code),
                _ => None,
            };
            let is_private_suspended = match agent.status() {
                AgentStatus::Running {
                    private_suspended, ..
                } => *private_suspended,
                _ => false,
            };
            let header_label = match agent.status() {
                AgentStatus::Running {
                    pinned_workspace, ..
                } => format!("{agent_name} · {pinned_workspace}"),
                AgentStatus::Exited { code, .. } => format!("{agent_name} · exited ({code})"),
                _ => agent_name.clone(),
            };
            let dir_short = project_dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| project_dir.display().to_string());
            let lines = agent.visible_lines();
            let focus_handle = agent_focus.clone();

            div()
                .id("agent-terminal-pane")
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_none()
                        .px(px(8.))
                        .py(px(5.))
                        .border_b_1()
                        .border_color(rgb(theme.border))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(11.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(theme.foreground))
                                        .child(header_label),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.secondary))
                                        .child(format!("cwd: {dir_short}")),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .id("agent-restart")
                                        .role(Role::Button)
                                        .aria_label("Restart agent")
                                        .cursor_pointer()
                                        .px(px(6.))
                                        .py(px(3.))
                                        .rounded(px(4.))
                                        .border_1()
                                        .border_color(rgb(theme.border))
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.secondary))
                                        .hover(|s| {
                                            s.bg(rgb(theme.selection))
                                                .text_color(rgb(theme.foreground))
                                        })
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.restart_agent_tab(window, cx);
                                        }))
                                        .child("↻"),
                                )
                                .child(
                                    div()
                                        .id("agent-popout")
                                        .role(Role::Button)
                                        .aria_label("Pop out agent terminal")
                                        .cursor_pointer()
                                        .px(px(7.))
                                        .py(px(3.))
                                        .rounded(px(4.))
                                        .border_1()
                                        .border_color(rgb(theme.border))
                                        .text_size(px(10.))
                                        .text_color(rgb(theme.accent))
                                        .hover(|s| s.bg(rgb(theme.selection)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pop_out_agent_tab(cx);
                                        }))
                                        .child("Pop out ↗"),
                                ),
                        ),
                )
                .when(is_private_suspended, |pane| {
                    pane.child(
                        div()
                            .flex_none()
                            .px(px(8.))
                            .py(px(4.))
                            .bg(rgb(theme.selection))
                            .text_size(px(10.))
                            .text_color(rgb(theme.sun))
                            .child("Private tab · OMASIUM_SESSION_TOKEN suspended"),
                    )
                })
                .child(
                    div()
                        .id("agent-pty-screen")
                        .track_focus(&focus_handle)
                        .tab_stop(true)
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p(px(8.))
                        .bg(rgb(theme.background))
                        .font_family(theme.font.clone())
                        .text_size(px((theme.size - 0.5).max(11.)))
                        .line_height(px((theme.size - 0.5).max(11.) * 1.4))
                        .text_color(rgb(theme.foreground))
                        .flex()
                        .flex_col()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                this.focus_agent_terminal(window, cx);
                            }),
                        )
                        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            if let Some(bytes) = key_event_to_pty_bytes(event) {
                                this.write_agent_input(&bytes);
                                cx.stop_propagation();
                            }
                        }))
                        .children(lines.into_iter().enumerate().map(|(idx, line)| {
                            div()
                                .id(("pty-line", idx))
                                .min_h(px(15.))
                                .child(if line.is_empty() {
                                    " ".to_owned()
                                } else {
                                    line
                                })
                        }))
                        .when_some(exited_code, |scr, code| {
                            scr.child(
                                div()
                                    .mt(px(8.))
                                    .text_size(px(11.))
                                    .text_color(rgb(theme.secondary))
                                    .child(format!(
                                        "[Agent exited with status {code} · click ↻ to restart]"
                                    )),
                            )
                        }),
                )
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_controller_starts_lazy_idle_with_zero_process_overhead() {
        let ctrl = AgentTabController::new();
        assert_eq!(ctrl.status(), &AgentStatus::Idle);
        assert!(!ctrl.is_running());
    }

    #[test]
    fn agent_launch_context_injects_unified_scope_and_suspends_token_on_private_tabs() {
        let normal = AgentLaunchContext {
            socket_path: PathBuf::from("/run/user/1000/omasium/broker.sock"),
            session_token: Some("tok_secret".into()),
            tab_id: "tab_01ABC".into(),
            workspace: "shell".into(),
            project_dir: PathBuf::from("/home/user/Projects/omarchy-shell"),
            is_private: false,
        };
        let env_map: std::collections::BTreeMap<_, _> = normal.env_pairs().into_iter().collect();
        assert_eq!(
            env_map.get("OMASIUM_SOCKET").map(String::as_str),
            Some("/run/user/1000/omasium/broker.sock")
        );
        assert_eq!(
            env_map.get("OMASIUM_TAB_ID").map(String::as_str),
            Some("tab_01ABC")
        );
        assert_eq!(
            env_map.get("OMASIUM_WORKSPACE").map(String::as_str),
            Some("shell")
        );
        assert_eq!(
            env_map.get("OMASIUM_PROJECT_DIR").map(String::as_str),
            Some("/home/user/Projects/omarchy-shell")
        );
        assert_eq!(
            env_map.get("OMASIUM_SESSION_TOKEN").map(String::as_str),
            Some("tok_secret")
        );

        let private = AgentLaunchContext {
            is_private: true,
            ..normal
        };
        let priv_map: std::collections::BTreeMap<_, _> = private.env_pairs().into_iter().collect();
        assert!(!priv_map.contains_key("OMASIUM_SESSION_TOKEN"));
    }

    #[test]
    fn terminal_buffer_strips_ansi_sequences_and_handles_carriage_return_and_clear() {
        let mut buf = TerminalBuffer::new();
        buf.push_bytes(b"\x1b[32mclaude\x1b[0m > hello\r\nsecond line");
        assert_eq!(buf.lines(), &["claude > hello", "second line"]);

        // Carriage return overwrites current line cleanly.
        buf.push_bytes(b"\rprogress 50%");
        assert_eq!(buf.lines().last().unwrap(), "progress 50%");

        // Clear screen (`ESC[2J`).
        buf.push_bytes(b"\x1b[2Jfresh");
        assert_eq!(buf.lines(), &["fresh"]);
    }

    #[test]
    fn read_default_agent_file_handles_missing_empty_and_configured_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent");
        assert_eq!(read_default_agent_file(&path), None);

        fs::write(&path, "   \n").unwrap();
        assert_eq!(read_default_agent_file(&path), None);

        fs::write(&path, "claude\n").unwrap();
        assert_eq!(read_default_agent_file(&path), Some("claude".to_owned()));
    }
}
